//! Resolved expressions and their evaluation (v0.4, SPEC §2).
//!
//! The parser produces `sql::Expr` trees over names; the planner
//! resolves them against the FROM sources into `RExpr` trees over
//! flat row slots, validating function names and column references
//! once, at prepare time. Evaluation then runs over materialised
//! rows (`RowData`) with SQLite's type-coercion rules:
//!
//! - arithmetic converts text operands by *prefix* numeric parse
//!   (`'12abc' + 0` is 12, `'abc' + 0` is 0); integer `/` truncates
//!   and division/modulo by zero yield NULL, never an error;
//! - comparisons follow `record::compare_values`, with SQLite's
//!   comparison-affinity adjustment (§4.2 of the datatype doc):
//!   each operand carries an affinity class derived from its
//!   expression shape — a column reference or CAST carries its
//!   column/cast affinity, a rowid reference is NUMERIC-class,
//!   anything else has no affinity. If exactly one side is
//!   NUMERIC-class, NUMERIC affinity is applied to the other
//!   side's value (whatever its class); else if one side is
//!   TEXT-class and the other has no affinity, TEXT affinity is
//!   applied to the no-affinity side; otherwise neither value is
//!   converted. (v0.8: the pre-v0.8 evaluator only adjusted when
//!   exactly one operand was a column reference, so a NUMERIC
//!   column compared against a TEXT column silently compared
//!   raw storage classes — a wrong answer, probed against the
//!   pinned oracle and fixed here. A BLOB-affinity column is
//!   its own class, *not* "no affinity": TEXT vs BLOB converts
//!   nothing, also oracle-probed.)
//! - `=`/`!=`/`<`/... with a NULL operand yield NULL; `IS`/`IS NOT`
//!   are the NULL-safe forms; AND/OR/NOT are three-valued.
//!
//! Aggregates are `RExpr::Agg` nodes, evaluated only in a group
//! context; bare (non-aggregate) subexpressions in an aggregate
//! query read the group's representative row (SQLite's rule).

use alloc::boxed::Box;
use core::cell::{Cell, OnceCell};

use crate::arena::{AVec, Arena};
use crate::error::{Error, Result, SchemaKind};
use crate::record::{
    Affinity, Coll, OwnedValue, apply_affinity, compare_coll, compare_values, render_int,
    render_real,
};
use crate::sql::{BinOp, Expr, Literal, SortOrder, eq_ci, handle_bytes};

/// One materialised row: flat column values across all FROM
/// sources, plus each source's rowid (None for a LEFT JOIN pad).
#[derive(Debug, Clone)]
pub struct RowData {
    pub vals: AVec<OwnedValue>,
    pub rowids: AVec<Option<i64>>,
    /// The values that have the JSON subtype (a row being written).
    pub subs: Subs,
}

/// The columns of a row being written whose value still has the JSON
/// subtype its expression gave it (`json`; empty without): the pin
/// keeps the row in registers until it is stored, and its generated
/// columns, CHECK constraints, RETURNING and triggers read them there.
#[derive(Debug, Clone, Default)]
pub struct Subs {
    #[cfg(feature = "json")]
    cols: Option<Box<AVec<usize>>>,
}

#[cfg_attr(not(feature = "json"), allow(unused_variables, clippy::unused_self))]
impl Subs {
    /// Whether column `i`'s value has it.
    #[inline]
    pub fn has(&self, i: usize) -> bool {
        #[cfg(feature = "json")]
        return self
            .cols
            .as_ref()
            .is_some_and(|c| c.iter().any(|x| *x == i));
        #[cfg(not(feature = "json"))]
        false
    }

    /// Whether no value has it.
    #[inline]
    pub fn is_empty(&self) -> bool {
        #[cfg(feature = "json")]
        return self.cols.is_none();
        #[cfg(not(feature = "json"))]
        true
    }

    /// Record whether column `i`'s value has it.
    pub fn set(&mut self, i: usize, on: bool) {
        #[cfg(feature = "json")]
        if self.has(i) != on {
            let mut c: AVec<usize> = self.cols.take().map_or_else(AVec::new, |c| *c);
            if on {
                c.push(i);
            } else {
                c = c.iter().copied().filter(|x| *x != i).collect();
            }
            self.cols = (!c.is_empty()).then(|| Box::new(c));
        }
    }

    /// Add the columns of `o`, a row laid out from slot `at`.
    #[cfg(feature = "json")]
    pub fn add(&mut self, o: &Subs, at: usize) {
        for i in o.cols.iter().flat_map(|c| c.iter()) {
            self.set(at + *i, true);
        }
    }
}

impl RowData {
    /// The row with NULLs up to `end` (`RExpr::Agg::end`).
    #[cfg(feature = "sql")]
    pub fn extended(&self, end: (u32, u32)) -> RowData {
        let (w, s) = to_slots(end);
        let mut r = self.clone();
        while r.vals.len() < w {
            r.vals.push(OwnedValue::Null);
        }
        while r.rowids.len() < s {
            r.rowids.push(None);
        }
        r
    }

    // Size: one copy on a microcontroller, inlined on a host.
    #[cfg_attr(target_os = "none", inline(never))]
    pub fn empty() -> RowData {
        RowData {
            vals: AVec::new(),
            rowids: AVec::new(),
            subs: Subs::default(),
        }
    }
}

/// Aggregate function kinds (v0.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggKind {
    Count,
    Sum,
    Avg,
    Total,
    Min,
    Max,
    /// `group_concat(X[, SEP])`, and (v0.16, `sql`)
    /// `string_agg(X, SEP)`.
    GroupConcat,
    /// `median(Y)` (v0.16, `sql`): `percentile(Y, 50)`.
    #[cfg(feature = "sql")]
    Median,
    /// `percentile(Y, P)`, P in 0 ..= 100 (v0.16, `sql`).
    #[cfg(feature = "sql")]
    Percentile,
    /// `percentile_cont(Y, P)`, P in 0 ..= 1 (v0.16, `sql`).
    #[cfg(feature = "sql")]
    PercentileCont,
    /// `percentile_disc(Y, P)`, P in 0 ..= 1 (v0.16, `sql`): the
    /// value at or below the interpolation point, no blending.
    #[cfg(feature = "sql")]
    PercentileDisc,
    /// `json_group_array` / `json_group_object` and their `jsonb_`
    /// forms (v0.16, `json`): the arguments are wrapped in the
    /// per-row JSON text (`json::JsonAgg::frag_fn`), which the fold
    /// joins.
    #[cfg(feature = "json")]
    Json(crate::json::JsonAgg),
    /// An application-defined aggregate (`functions`).
    #[cfg(feature = "functions")]
    User(crate::function::UserFn),
}

/// How an aggregate's `args` divide when it was written with an
/// aggregate ORDER BY and / or FILTER clause (v0.16, `sql`): the
/// first `nargs` are its arguments, the next `order.len()` its
/// ORDER BY keys (`order` holds their directions and
/// collations), and with `filter` the last one is its FILTER
/// expression. Keeping them in `args` lets every walker (column
/// shifts, subquery collection and substitution, aggregate
/// ownership, nested-aggregate misuse) see them unchanged.
#[cfg(feature = "sql")]
#[derive(Debug, Clone)]
pub struct AggExt {
    pub nargs: usize,
    pub order: AVec<SortOrder>,
    pub filter: bool,
    /// The pin's "ORDER BY is the argument" form of a DISTINCT
    /// aggregate (`group_concat(DISTINCT x ORDER BY x)`): the
    /// values are deduplicated by the sort itself, the *last* of
    /// equal keys surviving, instead of by the first-seen DISTINCT
    /// test.
    pub unique: bool,
    /// The call was spelled `string_agg` (v0.16, `explain`: EXPLAIN
    /// QUERY PLAN names the function as the pin does).
    #[cfg(feature = "explain")]
    pub string_agg: bool,
}

/// One aggregate node, taken apart (`agg_parts`): its kind and
/// flags, its own arguments, and (v0.16, `sql`) its ORDER BY
/// keys with their directions and its FILTER expression. Each
/// group row contributes the values of `inputs()` (arguments,
/// then keys) when the filter passes.
#[derive(Debug, Clone, Copy)]
pub struct AggParts<'a> {
    pub kind: AggKind,
    pub distinct: bool,
    pub star: bool,
    pub args: &'a [RExpr],
    inputs: &'a [RExpr],
    pub filter: Option<&'a RExpr>,
    pub order: &'a [SortOrder],
    pub unique: bool,
    /// `RExpr::Agg::end`.
    #[cfg(feature = "sql")]
    pub end: (u32, u32),
}

impl<'a> AggParts<'a> {
    /// The expressions each stepped row evaluates: the arguments,
    /// then the ORDER BY keys.
    pub fn inputs(&self) -> &'a [RExpr] {
        self.inputs
    }
}

/// Column slots and rowid sources as `RExpr::Agg::end` keeps them.
#[cfg(feature = "sql")]
fn slot_pair(w: usize, s: usize) -> Option<(u32, u32)> {
    Some((u32::try_from(w).ok()?, u32::try_from(s).ok()?))
}

/// `slot_pair` back.
#[cfg(feature = "sql")]
fn to_slots((w, s): (u32, u32)) -> (usize, usize) {
    (w as usize, s as usize)
}

/// Take an aggregate node apart (None for any other node).
pub fn agg_parts(e: &RExpr) -> Option<AggParts<'_>> {
    let RExpr::Agg {
        kind,
        marks,
        args,
        #[cfg(feature = "sql")]
        ext,
        #[cfg(feature = "sql")]
        end,
        ..
    } = e
    else {
        return None;
    };
    let all = args.as_slice();
    #[cfg(feature = "sql")]
    if let Some(x) = ext {
        let n = x.nargs.min(all.len());
        let k = n.saturating_add(x.order.len()).min(all.len());
        return Some(AggParts {
            kind: *kind,
            distinct: marks.has(AggMarks::DISTINCT),
            star: marks.has(AggMarks::STAR),
            args: all.get(..n).unwrap_or(&[]),
            inputs: all.get(..k).unwrap_or(&[]),
            filter: if x.filter { all.get(k) } else { None },
            order: x.order.as_slice(),
            unique: x.unique,
            end: *end,
        });
    }
    Some(AggParts {
        kind: *kind,
        distinct: marks.has(AggMarks::DISTINCT),
        star: marks.has(AggMarks::STAR),
        args: all,
        inputs: all,
        filter: None,
        order: &[],
        unique: false,
        #[cfg(feature = "sql")]
        end: *end,
    })
}

/// One group row's contribution to an aggregate (`agg_parts`):
/// None when its FILTER does not pass (NULL or false: the row is
/// not stepped, and nothing else of it is evaluated; AND / OR stop
/// early, `cond`), else the values of `inputs()` against the row
/// `ctx`.
pub fn agg_row<E>(p: &AggParts<'_>, ctx: &Ctx<'_>) -> Result<Option<AVec<OwnedValue>>, E> {
    if let Some(f) = p.filter
        && !cond::<E>(f, ctx)?
    {
        return Ok(None);
    }
    let mut vs = AVec::new();
    for a in p.inputs() {
        vs.push(eval::<E>(a, ctx)?);
    }
    Ok(Some(vs))
}

/// Scalar function kinds (v0.4). `MinN`/`MaxN` are the multi-arg
/// scalar forms of min/max.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalarFn {
    /// `x MATCH q` (v0.16, `fts5`): only a full-text table's
    /// constraint consumes it; evaluated, the pin's "unable to use
    /// function MATCH in the requested context".
    #[cfg(feature = "fts5")]
    Match,
    /// `bm25()`, `highlight()`, `snippet()` (v0.16, `fts5`): the
    /// first argument is a full-text table's hidden column.
    #[cfg(feature = "fts5")]
    Fts5(crate::fts5::aux::AuxFn),
    /// `fts5_locale(locale, text)`: a value a `locale=1` table stores
    /// with its locale (`config::locale_value`).
    #[cfg(feature = "fts5_options")]
    Fts5Locale,
    /// `fts5_insttoken(query)`: its argument (the subtype the pin gives
    /// it is read by extension functions only).
    #[cfg(feature = "fts5_options")]
    Fts5Insttoken,
    /// `fts5_source_id()`.
    #[cfg(feature = "fts5_options")]
    Fts5SourceId,
    /// `snippet()`, `offsets()`, `matchinfo()` and `optimize()` of an
    /// fts3 / fts4 table (leaf `fts4`).
    #[cfg(feature = "fts4")]
    Fts3(crate::fts3::aux::AuxFn),
    /// `fts3_tokenizer()`, as the pin answers it while
    /// `SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER` is off (leaf `fts4`).
    #[cfg(feature = "fts4")]
    Fts3Tokenizer,
    /// `rtreenode(ndim, blob)` / `rtreedepth(blob)` (v0.16,
    /// `rtree`): the pin's R*Tree test functions.
    #[cfg(feature = "rtree")]
    RtreeNode,
    #[cfg(feature = "rtree")]
    RtreeDepth,
    Abs,
    Length,
    Upper,
    Lower,
    Coalesce,
    Nullif,
    Typeof,
    Substr,
    Round,
    Hex,
    Trim,
    Ltrim,
    Rtrim,
    Replace,
    Instr,
    Sign,
    Iif,
    MinN,
    MaxN,
    /// `like(pattern, subject[, escape])` (v0.16, `sql`).
    #[cfg(feature = "sql")]
    Like,
    /// `glob(pattern, subject)` (v0.16, `sql`).
    #[cfg(feature = "sql")]
    Glob,
    /// `~x` (v0.16, `sql`): bitwise NOT of the operand's
    /// integer value.
    #[cfg(feature = "sql")]
    BitNot,
    /// A row value's elements (v0.16, `sql`): only ever the left
    /// operand or an item of an `InList` (a row-value IN test),
    /// which evaluates it element by element; on its own it is
    /// `SchemaKind::RowValueMisused`.
    #[cfg(feature = "sql")]
    Vector,
    /// `printf()` / `format()` (v0.16, `sql`): `func::printf`.
    #[cfg(feature = "sql")]
    Printf,
    /// `quote(X)` (v0.16, `sql`).
    #[cfg(feature = "sql")]
    Quote,
    /// `char(X, ...)` (v0.16, `sql`).
    #[cfg(feature = "sql")]
    Char,
    /// `unicode(X)` (v0.16, `sql`).
    #[cfg(feature = "sql")]
    Unicode,
    /// `zeroblob(N)` (v0.16, `sql`).
    #[cfg(feature = "sql")]
    Zeroblob,
    /// `randomblob(N)` (v0.16, `sql`): reads the connection's
    /// random stream (`Env::prng`).
    #[cfg(feature = "sql")]
    Randomblob,
    /// `random()` (v0.16, `sql`).
    #[cfg(feature = "sql")]
    Random,
    /// `last_insert_rowid()` (v0.16, `sql`): `Env::last_rowid`.
    #[cfg(feature = "sql")]
    LastInsertRowid,
    /// `changes()` (v0.16, `sql`): `Env::changes`.
    #[cfg(feature = "sql")]
    Changes,
    /// `total_changes()` (v0.16, `sql`): `Env::total_changes`.
    #[cfg(feature = "sql")]
    TotalChanges,
    /// `likely(X)` / `unlikely(X)` / `likelihood(X, P)` (v0.16,
    /// `sql`): X itself (P is a planner hint, checked at
    /// resolution).
    #[cfg(feature = "sql")]
    Likely,
    /// `concat(X, ...)` (v0.16, `sql`).
    #[cfg(feature = "sql")]
    Concat,
    /// `concat_ws(SEP, X, ...)` (v0.16, `sql`).
    #[cfg(feature = "sql")]
    ConcatWs,
    /// `octet_length(X)` (v0.16, `sql`).
    #[cfg(feature = "sql")]
    OctetLength,
    /// `unhex(X[, Y])` (v0.16, `sql`).
    #[cfg(feature = "sql")]
    Unhex,
    /// `sqlite_version()` (v0.16, `sql`): the claim version,
    /// `'3.54.1'`.
    #[cfg(feature = "sql")]
    SqliteVersion,
    /// `sqlite_source_id()` (v0.17, `sql`): the pin's source id.
    #[cfg(feature = "sql")]
    SqliteSourceId,
    /// `sqlite_compileoption_used(X)` (v0.17, `sql`): whether hipp
    /// claims the compile option (`crate::func::COMPILE_OPTIONS`).
    #[cfg(feature = "sql")]
    CompileoptionUsed,
    /// `sqlite_compileoption_get(N)` (v0.17, `sql`): the N-th
    /// claimed compile option, or NULL.
    #[cfg(feature = "sql")]
    CompileoptionGet,
    /// `unistr(X)` (v0.17, `sql`): X with its `\` escapes decoded.
    #[cfg(feature = "sql")]
    Unistr,
    /// `unistr_quote(X)` (v0.17, `sql`): `quote(X)`, with a text's
    /// control characters written as `unistr()` escapes.
    #[cfg(feature = "sql")]
    UnistrQuote,
    /// The math functions (v0.16, leaf feature `math`):
    /// `crate::math::eval`.
    #[cfg(feature = "math")]
    Math(crate::math::MathFn),
    /// The JSON functions (v0.16, leaf feature `json`):
    /// `crate::json::eval`, over arguments evaluated with their
    /// JSON subtype (`eval_json_arg`).
    #[cfg(feature = "json")]
    Json(crate::json::JsonFn),
    /// The date and time functions (v0.16, leaf feature
    /// `datetime`): `crate::datetime::eval`.
    #[cfg(feature = "datetime")]
    Date(crate::datetime::DateFn),
    /// `RAISE(kind[, message])` (v0.16, `triggers`): evaluating it
    /// records the message (`Env::raise_msg`) and fails with the
    /// kind's error (`SchemaKind::RaiseIgnore`, ...), which the
    /// trigger engine acts on.
    #[cfg(feature = "triggers")]
    Raise(crate::sql::ast::RaiseKind),
    /// An application-defined function (`functions`).
    #[cfg(feature = "functions")]
    User(crate::function::UserFn),
}

impl ScalarFn {
    /// Whether the pin registers the function `SQLITE_FUNC_SLOCHNG`
    /// (v0.17: its `DFUNCTION`s): non-deterministic, yet constant
    /// within a statement.
    #[cfg(feature = "sql")]
    pub fn slow_change(self) -> bool {
        matches!(
            self,
            ScalarFn::SqliteVersion
                | ScalarFn::SqliteSourceId
                | ScalarFn::CompileoptionUsed
                | ScalarFn::CompileoptionGet
        )
    }

    /// Whether the pin counts the function non-deterministic
    /// (v0.16): refused in generated columns.
    #[cfg(feature = "sql")]
    pub fn nondeterministic(self) -> bool {
        #[cfg(feature = "functions")]
        if let ScalarFn::User(f) = self {
            return !f.deterministic();
        }
        matches!(
            self,
            ScalarFn::Random
                | ScalarFn::Randomblob
                | ScalarFn::LastInsertRowid
                | ScalarFn::Changes
                | ScalarFn::TotalChanges
                | ScalarFn::SqliteVersion
                | ScalarFn::SqliteSourceId
                | ScalarFn::CompileoptionUsed
                | ScalarFn::CompileoptionGet
        ) || {
            #[cfg(feature = "fts5_options")]
            {
                matches!(self, ScalarFn::Fts5Locale | ScalarFn::Fts5Insttoken)
            }
            #[cfg(not(feature = "fts5_options"))]
            false
        } || {
            #[cfg(feature = "datetime")]
            {
                matches!(self, ScalarFn::Date(d) if d.nondeterministic())
            }
            #[cfg(not(feature = "datetime"))]
            false
        }
    }

    /// Whether a generated column or index may not call it: also the
    /// extension functions the pin registers without
    /// `SQLITE_DETERMINISTIC` though they always answer the same
    /// (v0.17, #55; they were accepted).
    #[cfg(feature = "sql")]
    pub fn varies_in_schema(self) -> bool {
        #[cfg(feature = "fts5")]
        if matches!(self, ScalarFn::Match | ScalarFn::Fts5(_)) {
            return true;
        }
        #[cfg(feature = "rtree")]
        if matches!(self, ScalarFn::RtreeNode | ScalarFn::RtreeDepth) {
            return true;
        }
        self.nondeterministic()
    }
}

/// Whether any function call in `e` (outside subquery plans)
/// satisfies `f` (v0.16).
#[cfg(feature = "sql")]
pub fn any_scalar(e: &RExpr, f: &dyn Fn(ScalarFn) -> bool) -> bool {
    let any = |x: &RExpr| any_scalar(x, f);
    match e {
        RExpr::Scalar(g, args) => f(*g) || args.iter().any(any),
        RExpr::Win(_, args) => args.iter().any(any),
        RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_)
        | RExpr::SubScalar(_)
        | RExpr::SubExists(_) => false,
        RExpr::InSub(x, ..) => any(x),
        RExpr::Agg { args, .. } => args.iter().any(any),
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => any(a) || any(b),
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => any(a),
        RExpr::InList(x, l, ..) => any(x) || l.iter().any(any),
        RExpr::Between(x, a, b, _) => any(x) || any(a) || any(b),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            base.as_deref().is_some_and(any)
                || whens.iter().any(|(w, t)| any(w) || any(t))
                || otherwise.as_deref().is_some_and(any)
        }
    }
}

/// A window call's description (v0.16, `window`; see
/// `RExpr::Win`).
#[cfg(feature = "window")]
pub type WinBox = Box<crate::window::WinCall>;
/// Uninhabited without `window`: `RExpr::Win` cannot be built,
/// and the walkers' arms for it compile away.
#[cfg(not(feature = "window"))]
pub type WinBox = core::convert::Infallible;

/// What marks an aggregate call ([`RExpr::Agg`]). (One byte, for the
/// size of an `RExpr`.)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AggMarks(u8);

impl AggMarks {
    /// The call has DISTINCT.
    pub const DISTINCT: AggMarks = AggMarks(1);
    /// The argument is `*`.
    pub const STAR: AggMarks = AggMarks(2);
    /// An enclosing query's aggregate in the result list or
    /// ORDER BY of an EXISTS subquery (v0.16 review fix,
    /// `mark_exists_inert`): the pin never evaluates those
    /// terms, so the aggregate is no misuse where its owner
    /// cannot aggregate (`WHERE EXISTS (SELECT max(t.a) FROM
    /// u)`) and does not make the EXISTS subquery an
    /// aggregate one. It still makes its owner an aggregate
    /// query from the owner's result list (`SELECT
    /// EXISTS(SELECT max(t.a) FROM u) FROM t` is one row) —
    /// see `has_result_agg`. Evaluates as NULL.
    pub const INERT: AggMarks = AggMarks(4);
    /// Copied in from an enclosing query's result-column
    /// alias (v0.16 review fix, `alias_from_outer`): the pin
    /// substitutes an alias without re-resolving it, so such
    /// an aggregate is no misuse in a subquery's WHERE
    /// (`HAVING EXISTS (SELECT 1 FROM t x WHERE x.b = s)`
    /// over `sum(b) AS s`), where a written one is.
    pub const ALIAS: AggMarks = AggMarks(8);

    /// The marks of a written call.
    pub fn new(distinct: bool, star: bool) -> AggMarks {
        let mut m = AggMarks::default();
        m.set(Self::DISTINCT, distinct);
        m.set(Self::STAR, star);
        m
    }
    pub const fn has(self, m: AggMarks) -> bool {
        self.0 & m.0 != 0
    }
    /// Add `m`, if `on`.
    pub fn set(&mut self, m: AggMarks, on: bool) {
        if on {
            self.0 |= m.0;
        }
    }
}

/// A resolved expression: column references are flat slot indices
/// into `RowData::vals`; `Rowid(src)` reads `RowData::rowids[src]`.
// Size: the tag is a word, and the fields of each variant follow in the
// order they are written in, so that a node is copied in whole words. With
// the one-byte tag that rustc picks, each `?` on a node copied the bytes
// next to the tag one by one (4 KB of `max`).
#[derive(Debug)]
#[repr(u32)]
pub enum RExpr {
    Literal(OwnedValue),
    /// A computed subquery result value carrying the result
    /// column's affinity (v0.8): evaluation yields the value
    /// unchanged, but comparisons treat it as an operand of
    /// this affinity class — a scalar / IN subquery whose
    /// single result item is a direct column reference (or
    /// CAST, or rowid) compares with that column's affinity
    /// in SQLite, which the plain `Literal` substitution of
    /// v0.6 silently dropped (oracle-probed: `'002' = (SELECT
    /// int_col ...)` is true there). Produced only by
    /// `substitute`; never by the resolver.
    ///
    /// v0.16 (`triggers`): a trigger program's `NEW.col` /
    /// `OLD.col` is one too — no affinity (`None`, the pin's
    /// `TK_TRIGGER` carries none for a column) and the column's
    /// collating sequence, which a comparison takes as it takes a
    /// column's; the rowid carries INTEGER affinity and no
    /// collation. Every other producer gives an affinity and no
    /// collation.
    AffLiteral(OwnedValue, Option<Affinity>, Option<Coll>),
    /// A column slot with its comparison affinity and its
    /// collating sequence (v0.16: the column's `COLLATE`; a
    /// derived table's column carries its subquery item's;
    /// `None` for a register reference — an upsert's
    /// `excluded.<col>` — which has none, so the other
    /// operand's collation decides a comparison).
    Column(usize, Affinity, Option<Coll>),
    Rowid(usize),
    Binary(BinOp, Box<RExpr>, Box<RExpr>),
    Neg(Box<RExpr>),
    /// Unary plus (v0.16): the operand's value, with no
    /// comparison affinity (the operand's collation passes).
    Pos(Box<RExpr>),
    Not(Box<RExpr>),
    IsNull(Box<RExpr>, bool),
    /// `x [NOT] IN (list)`: (operand, items, negated, from_sub).
    /// `from_sub` marks the literal list an `InSub` substitutes
    /// (v0.16): its items compare by the binary rule (the pin's
    /// comparison affinity for `IN (SELECT ...)`), while a
    /// written list converts by the left operand's affinity
    /// alone.
    InList(Box<RExpr>, InItems, bool, bool),
    /// A scalar subquery (v0.6): never evaluated directly — the
    /// executor computes it per outer row and substitutes the
    /// result as a `Literal` before `eval` runs (see
    /// `substitute`). Evaluating one is `Error::Unsupported`.
    SubScalar(Box<SubPlan>),
    /// An EXISTS subquery (v0.6): substituted like `SubScalar`.
    SubExists(Box<SubPlan>),
    /// `x [NOT] IN (SELECT ...)` (v0.6): substituted to an
    /// `InList` of literals before evaluation.
    InSub(Box<RExpr>, Box<SubPlan>, bool),
    Between(Box<RExpr>, Box<RExpr>, Box<RExpr>, bool),
    Like(Box<RExpr>, Box<RExpr>, bool),
    Case {
        base: Option<Box<RExpr>>,
        whens: AVec<(RExpr, RExpr)>,
        otherwise: Option<Box<RExpr>>,
    },
    Scalar(ScalarFn, AVec<RExpr>),
    Cast(Box<RExpr>, Affinity),
    /// `expr COLLATE name` (v0.16): evaluates to the operand;
    /// comparisons it takes part in use this collation (the
    /// pin's `EP_Collate`: an explicit collation anywhere in an
    /// operand wins over column collations). Also produced by
    /// `substitute` to carry an IN subquery's comparison
    /// collation onto its left operand.
    Collate(Box<RExpr>, Coll, crate::record::Implicit),
    Agg {
        /// Which query the aggregate belongs to (v0.16 fix,
        /// ungated): 0 is the query whose expression holds it;
        /// `n` is the query `n` subquery levels out. The pin
        /// gives an aggregate to the innermost query whose FROM
        /// sources its arguments reference (`SELECT (SELECT
        /// max(t.a) FROM u) FROM t` aggregates over t, one row);
        /// arguments referencing no column keep it local. The
        /// owner folds it per group and substitutes the value
        /// into the subquery before executing it (see
        /// `visit_aggs`, `session::eval_group_sub`).
        lvl: u8,
        marks: AggMarks,
        kind: AggKind,
        /// The ORDER BY / FILTER layout of `args` (v0.16, `sql`);
        /// None when the call had neither clause.
        #[cfg(feature = "sql")]
        ext: Option<Box<AggExt>>,
        /// Where the rows of a subquery in the arguments start: the
        /// column slots and rowid sources of every query in scope where
        /// the aggregate was written (v0.17, `sql`). Its owner, fewer
        /// levels in, evaluates the arguments against a row made this
        /// long (`RowData::extended`).
        #[cfg(feature = "sql")]
        end: (u32, u32),
        args: AVec<RExpr>,
    },
    /// A subquery whose execution failed with an evaluation error
    /// (v0.16 review fix): `substitute` puts it where the
    /// subquery's value would go, and evaluating it raises
    /// `Error::Schema { kind }`. The pin only runs a subquery when
    /// evaluation reaches it, so `coalesce(1, (SELECT
    /// abs(-9223372036854775808)))` is 1 there; the executor
    /// computes subqueries before evaluating, and this keeps
    /// their errors for the moment (if any) they are read.
    /// Produced only by `substitute`; never by the resolver.
    Raise(SchemaKind),
    /// A window function call (v0.16, `window`): what the call is
    /// (function, frame, the layout of the children) and its
    /// children — arguments, FILTER, PARTITION BY and ORDER BY
    /// terms, all evaluated per input row of the window (a row,
    /// or a group of an aggregate query). Every walker sees the
    /// children, so subqueries, correlation and aggregates inside
    /// them behave as anywhere else. Never evaluated directly:
    /// the executor computes the windows over the whole input and
    /// puts each call's value in its place (`window::fill`)
    /// before the result columns evaluate. Without `window` the
    /// variant cannot be built (`WinBox` is uninhabited).
    Win(WinBox, AVec<RExpr>),
}

/// The items of an [`RExpr::InList`] (v0.17). A list of literals tested
/// on more than [`InItems::UNSORTED`] rows is also kept sorted, as the
/// pin's ephemeral index holds it, so a row costs a search instead of a
/// comparison per item.
/// Changing the items, or copying them, forgets the sorted copy.
#[derive(Debug, Default)]
pub struct InItems {
    items: AVec<RExpr>,
    set: OnceCell<Box<InSet>>,
    /// Rows tested item by item so far, or [`InItems::COMPUTED`].
    tested: Cell<u8>,
}

/// The values of an IN list that are not NULL, converted by `aff` and
/// sorted under `coll`.
#[derive(Debug)]
struct InSet {
    aff: Affinity,
    coll: Coll,
    null: bool,
    vals: AVec<OwnedValue>,
}

impl InItems {
    /// How many rows are tested item by item first: sorting costs about
    /// as much as testing three.
    const UNSORTED: u8 = 4;
    /// An item is not a literal, so every row computes the list.
    const COMPUTED: u8 = u8::MAX;

    /// The sorted values, for a comparison under `aff` and `coll`. `None`
    /// where the items must be tested one by one: on the first rows (the
    /// only ones of many statements), for an item that is not a literal,
    /// and under a collation that is not built in, which need not be a
    /// total order.
    fn sorted<E>(&self, aff: Affinity, coll: Coll, ctx: &Ctx<'_>) -> Result<Option<&InSet>, E> {
        if let Some(s) = self.set.get() {
            return Ok((s.aff == aff && s.coll == coll).then_some(&**s));
        }
        let n = self.tested.get();
        if n < Self::UNSORTED {
            self.tested.set(n + 1);
            return Ok(None);
        }
        if n == Self::COMPUTED || !matches!(coll, Coll::Binary | Coll::NoCase | Coll::Rtrim) {
            return Ok(None);
        }
        let literal = |e: &RExpr| match e {
            RExpr::Neg(v) => matches!(**v, RExpr::Literal(_)),
            e => matches!(e, RExpr::Literal(_)),
        };
        if !self.items.iter().all(literal) {
            self.tested.set(Self::COMPUTED);
            return Ok(None);
        }
        let mut vals = AVec::new();
        for i in self.items.iter() {
            let v = eval_body::<E>(i, ctx)?;
            if !matches!(v, OwnedValue::Null) {
                vals.push(apply_cmp_affinity(v, aff));
            }
        }
        crate::arena::sort_by(vals.as_mut_slice(), &mut |a: &OwnedValue, b| {
            compare_coll(&a.as_value(), &b.as_value(), coll)
        });
        let null = vals.len() < self.items.len();
        Ok(Some(self.set.get_or_init(|| {
            Box::new(InSet {
                aff,
                coll,
                null,
                vals,
            })
        })))
    }
}

impl From<AVec<RExpr>> for InItems {
    fn from(items: AVec<RExpr>) -> InItems {
        InItems {
            items,
            ..InItems::default()
        }
    }
}

impl Clone for InItems {
    fn clone(&self) -> InItems {
        self.items.clone().into()
    }
}

impl core::ops::Deref for InItems {
    type Target = AVec<RExpr>;
    fn deref(&self) -> &AVec<RExpr> {
        &self.items
    }
}

impl core::ops::DerefMut for InItems {
    fn deref_mut(&mut self) -> &mut AVec<RExpr> {
        self.set = OnceCell::new();
        self.tested = Cell::default();
        &mut self.items
    }
}

/// Written out, not derived: a derived `clone` is `#[inline]`, so the
/// library and each crate that uses it got a copy of its own (v0.17 size
/// pass).
#[allow(clippy::clone_on_copy)]
impl Clone for RExpr {
    fn clone(&self) -> Self {
        match self {
            Self::Literal(a) => Self::Literal(a.clone()),
            Self::AffLiteral(a, b, c) => Self::AffLiteral(a.clone(), b.clone(), c.clone()),
            Self::Column(a, b, c) => Self::Column(a.clone(), b.clone(), c.clone()),
            Self::Rowid(a) => Self::Rowid(a.clone()),
            Self::Binary(a, b, c) => Self::Binary(a.clone(), b.clone(), c.clone()),
            Self::Neg(a) => Self::Neg(a.clone()),
            Self::Pos(a) => Self::Pos(a.clone()),
            Self::Not(a) => Self::Not(a.clone()),
            Self::IsNull(a, b) => Self::IsNull(a.clone(), b.clone()),
            Self::InList(a, b, c, d) => Self::InList(a.clone(), b.clone(), c.clone(), d.clone()),
            Self::SubScalar(a) => Self::SubScalar(a.clone()),
            Self::SubExists(a) => Self::SubExists(a.clone()),
            Self::InSub(a, b, c) => Self::InSub(a.clone(), b.clone(), c.clone()),
            Self::Between(a, b, c, d) => Self::Between(a.clone(), b.clone(), c.clone(), d.clone()),
            Self::Like(a, b, c) => Self::Like(a.clone(), b.clone(), c.clone()),
            Self::Case {
                base,
                whens,
                otherwise,
            } => Self::Case {
                base: base.clone(),
                whens: whens.clone(),
                otherwise: otherwise.clone(),
            },
            Self::Scalar(a, b) => Self::Scalar(a.clone(), b.clone()),
            Self::Cast(a, b) => Self::Cast(a.clone(), b.clone()),
            Self::Collate(a, b, c) => Self::Collate(a.clone(), b.clone(), c.clone()),
            Self::Agg {
                kind,
                marks,
                args,
                lvl,
                #[cfg(feature = "sql")]
                ext,
                #[cfg(feature = "sql")]
                end,
            } => Self::Agg {
                kind: kind.clone(),
                marks: marks.clone(),
                args: args.clone(),
                lvl: lvl.clone(),
                #[cfg(feature = "sql")]
                ext: ext.clone(),
                #[cfg(feature = "sql")]
                end: end.clone(),
            },
            Self::Raise(a) => Self::Raise(a.clone()),
            #[cfg(feature = "window")]
            Self::Win(a, b) => Self::Win(a.clone(), b.clone()),
            #[cfg(not(feature = "window"))]
            Self::Win(a, _) => match *a {},
        }
    }
}

/// `SourceDesc::db` of a CHECK constraint's or partial index's
/// table (v0.16 review fix, `sql`): the pin ignores the schema part
/// of a three-part name there (`main.t.a`, `temp.t.a`, even
/// `bogus.t.a` reach table `t`, whichever database holds it).
#[cfg(feature = "sql")]
pub const DB_ANY: u8 = 0xff;

/// One FROM source for resolution: qualifier (alias if given, else
/// the table name), column names + affinities in table order, and
/// the rowid-alias column index if any.
#[derive(Debug, Clone)]
pub struct SourceDesc {
    pub qualifier: AVec<u8>,
    pub columns: AVec<(AVec<u8>, Affinity)>,
    pub rowid_alias: Option<usize>,
    /// Whether an unqualified / qualified `rowid` reference may
    /// resolve to this source's rowid (v0.9): true for real
    /// tables, false for derived tables — the pin answers
    /// "no such column: rowid" for `SELECT rowid FROM
    /// (SELECT ...) s` (a derived column literally NAMED rowid
    /// still resolves, as an ordinary column).
    pub has_rowid: bool,
    /// How this source joins the sources on its left (v0.16):
    /// unqualified references to a USING column pick a side by
    /// it (see `resolve_column_in_group`).
    pub kind: crate::sql::JoinKind,
    /// This source's USING column names (v0.16; NATURAL joins
    /// fill it with the common columns): empty without one.
    pub using: AVec<AVec<u8>>,
    /// Per-column collating sequences (v0.16), parallel to
    /// `columns`; a missing entry (the default: empty) is
    /// BINARY.
    pub colls: AVec<Coll>,
    /// The source's columns are register references (v0.16:
    /// an upsert's `excluded` row): no affinity and no
    /// collation in comparisons, as on the pin.
    pub registers: bool,
    /// The source is the main schema table read without an alias
    /// (v0.16): `sqlite_master` and `sqlite_schema` both qualify
    /// its columns, as on the pin.
    pub schema_table: bool,
    /// The table an ALTER TABLE is renaming (v0.16, `sql`): every
    /// reference resolved to this source is recorded in the shared
    /// trace, with whether the source was read under an alias.
    #[cfg(feature = "sql")]
    pub trace: Option<(alloc::rc::Rc<core::cell::RefCell<AlterTrace>>, bool)>,
    /// The database a table or view source lives in (v0.16, `sql`):
    /// 1 main, 2 temp; 0 for anything else (a derived table, a CTE,
    /// `excluded`), which no three-part name `schema.table.column`
    /// reaches. A table-valued function is main's (1), as on the
    /// pin; a CHECK constraint's or partial index's table is
    /// `DB_ANY`, which every schema part reaches.
    #[cfg(feature = "sql")]
    pub db: u8,
    /// How the pin's flattener treats this FROM subquery (#112).
    #[cfg(feature = "sql")]
    pub merge: Merge,
    /// The attached database's name a three-part name reaches this
    /// source by (v0.16, `attach`; empty for main / temp sources).
    #[cfg(feature = "attach")]
    pub dbname: AVec<u8>,
    /// A `json_each` / `json_tree` source (v0.16, `json`): its
    /// `json` and `root` columns are hidden from `*`, and its
    /// `value` column carries the JSON subtype for an array or
    /// object (`json::Op::EachValue`).
    #[cfg(feature = "json")]
    pub json_tvf: u8,
    /// A FROM subquery's columns that hold `json::Op::Mark` values
    /// (v0.17, `json`; `jsub::mark_derived`): read through `Unmark`.
    #[cfg(feature = "json")]
    pub marked: AVec<usize>,
    /// A virtual table's columns `*` shows (v0.16, `vtab`): the
    /// rest are HIDDEN. 0: all.
    #[cfg(feature = "vtab")]
    pub vt_visible: usize,
    /// A full-text table's hidden table-name column (v0.16, `fts5`):
    /// the only argument its auxiliary functions take first.
    #[cfg(feature = "fts5")]
    pub fts_col: Option<usize>,
    /// It is an fts3 / fts4 table (leaf `fts4`).
    #[cfg(feature = "fts4")]
    pub fts3: bool,
    /// A parenthesised join's columns (v0.17, `nested_from`), parallel
    /// to `columns`: which source inside each came from. Empty for
    /// every other source.
    #[cfg(feature = "nested_from")]
    pub nest: AVec<crate::nested::Nest>,
}

/// What an ALTER TABLE learns from planning a view (v0.16, `sql`):
/// the name tokens that resolved to the table being altered. Each
/// position is an `ABytes::pos` of the view's parsed text — a token
/// handle — so the rename can edit exactly those tokens, as the
/// pin's `renameColumnFunc` / `renameTableFunc` edit theirs.
#[cfg(feature = "sql")]
#[derive(Debug, Default)]
pub struct AlterTrace {
    /// The altered table's name.
    pub table: AVec<u8>,
    /// FROM-clause name tokens that read the table.
    pub from: AVec<u32>,
    /// Column references resolved to the table.
    pub hits: AVec<TraceHit>,
}

/// One reference to the altered table's column (v0.16, `sql`).
#[cfg(feature = "sql")]
#[derive(Debug, Clone, Copy)]
pub struct TraceHit {
    /// The column-name token (`None` for `t.rowid` and `t.*`).
    pub name: Option<u32>,
    /// The column's index in the table (`usize::MAX` without one).
    pub col: usize,
    /// The qualifier token, when the source was read under the
    /// table's own name (an alias is never the table's token).
    pub qual: Option<u32>,
}

/// Record a resolved column reference in the trace of the source it
/// resolved to (v0.16, `sql`; see `AlterTrace`): the first scope, in
/// resolution order, holding a source that matches is the one the
/// reference read; a scope whose result alias answered is not.
#[cfg(feature = "sql")]
fn trace_column(
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    table: Option<crate::arena::ABytes>,
    name: crate::arena::ABytes,
    arena: &Arena,
) {
    let q = table.map(|h| handle_bytes(arena, h));
    let n = handle_bytes(arena, name);
    for g in core::iter::once(cur).chain(enclosing.iter()) {
        let mut any = false;
        for src in g.sources.iter() {
            if let Some(q) = q
                && !src.named(q)
            {
                continue;
            }
            // `rowid` names the INTEGER PRIMARY KEY column when
            // there is one (the pin renames it with that column).
            let mut ci = src.column_index(n);
            let rowid = ci.is_none() && is_rowid_name(n) && src.has_rowid;
            if rowid {
                ci = src.rowid_alias;
            }
            if ci.is_none() && !(rowid && q.is_some()) {
                continue;
            }
            any = true;
            if let Some((tr, aliased)) = &src.trace {
                tr.borrow_mut().hits.push(TraceHit {
                    name: ci.map(|_| name.pos),
                    col: ci.unwrap_or(usize::MAX),
                    qual: table.filter(|_| !*aliased).map(|h| h.pos),
                });
            }
        }
        if any || (q.is_none() && g.aliases.iter().any(|(a, _)| eq_ci(a.as_slice(), n))) {
            return;
        }
    }
}

/// Record `q.*` over the altered table (v0.16, `sql`).
#[cfg(feature = "sql")]
pub fn trace_star(cur: &ScopeGroup, q: crate::arena::ABytes, arena: &Arena) {
    let qn = handle_bytes(arena, q);
    for src in cur.sources.iter() {
        if src.named(qn)
            && let Some((tr, false)) = &src.trace
        {
            tr.borrow_mut().hits.push(TraceHit {
                name: None,
                col: usize::MAX,
                qual: Some(q.pos),
            });
        }
    }
}

/// Whether the pin merges a FROM subquery into its reader, where its
/// computed columns are then expressions rather than columns: its
/// constant propagation fixes only columns (`fix_constants`).
#[cfg(feature = "sql")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Merge {
    Never,
    /// A UNION ALL, merged arm by arm into a reader that neither
    /// aggregates nor is DISTINCT.
    Arms,
    /// One the reader joins with a RIGHT or FULL JOIN: merged where the
    /// WHERE clause makes that an inner join, as a term comparing it
    /// with the other side does. (hipp keeps such a join as written.)
    Inner,
    Always,
}

#[cfg(feature = "sql")]
impl Merge {
    /// Of a subquery planned as `d`. `flat`: the flattener's model
    /// merges it, when it is one core.
    pub fn of(d: &SubPlan, flat: bool) -> Merge {
        // (No aggregate, DISTINCT or FROM-less core merges.)
        let plain =
            |c: &SubPlan| !c.has_agg && !c.distinct && !c.sources.is_empty() && c.limit.is_none();
        if d.compound.is_empty() {
            return if flat && !d.has_agg && !d.distinct && !d.sources.is_empty() {
                Merge::Always
            } else {
                Merge::Never
            };
        }
        let same = |c: &SubPlan| {
            c.items.len() == d.items.len()
                && c.items
                    .iter()
                    .zip(d.items.iter())
                    .all(|(a, b)| item_result_affinity(a) == item_result_affinity(b))
        };
        if d.mat == 0
            && plain(d)
            && d.compound
                .iter()
                .all(|(op, c)| *op == crate::sql::CompoundOp::UnionAll && plain(c) && same(c))
        {
            Merge::Arms
        } else {
            Merge::Never
        }
    }
}

impl SourceDesc {
    /// The database's name the pin writes before this source's columns
    /// when it expands `*`.
    #[cfg(feature = "error_text")]
    fn db_name(&self) -> &[u8] {
        #[cfg(feature = "attach")]
        if !self.dbname.is_empty() {
            return self.dbname.as_slice();
        }
        match self.db {
            1 => b"main",
            2 => b"temp",
            _ => b"*",
        }
    }

    /// A source joined as an inner join with no USING columns
    /// (the planner fills `kind` / `using` for joined sources).
    #[inline(never)]
    pub fn new(
        qualifier: AVec<u8>,
        columns: AVec<(AVec<u8>, Affinity)>,
        rowid_alias: Option<usize>,
        has_rowid: bool,
    ) -> SourceDesc {
        SourceDesc {
            qualifier,
            columns,
            rowid_alias,
            has_rowid,
            kind: crate::sql::JoinKind::Inner,
            using: AVec::new(),
            colls: AVec::new(),
            registers: false,
            schema_table: false,
            #[cfg(feature = "sql")]
            trace: None,
            #[cfg(feature = "sql")]
            db: 0,
            #[cfg(feature = "sql")]
            merge: Merge::Never,
            #[cfg(feature = "attach")]
            dbname: AVec::new(),
            #[cfg(feature = "json")]
            json_tvf: 0,
            #[cfg(feature = "json")]
            marked: AVec::new(),
            #[cfg(feature = "vtab")]
            vt_visible: 0,
            #[cfg(feature = "fts5")]
            fts_col: None,
            #[cfg(feature = "fts4")]
            fts3: false,
            #[cfg(feature = "nested_from")]
            nest: AVec::new(),
        }
    }

    /// The name a parenthesised join's column keeps of this source
    /// (`nested::Nest::table`): the schema table by its real name.
    #[cfg(feature = "nested_from")]
    pub fn table_name(&self) -> AVec<u8> {
        if self.schema_table && self.db != 2 {
            let mut n = AVec::new();
            n.extend_from_slice(b"sqlite_master");
            return n;
        }
        self.qualifier.clone()
    }

    /// Whether a three-part name of database `db` (0: none
    /// written) may reach this source (v0.16, `sql`).
    #[cfg(feature = "sql")]
    pub fn in_db(&self, db: u8) -> bool {
        db == 0 || self.db == db || self.db == DB_ANY
    }

    /// Whether qualifier `q` names this source.
    pub fn named(&self, q: &[u8]) -> bool {
        // The temp database's schema table is its
        // `sqlite_temp_schema` / `sqlite_temp_master` only (v0.16
        // review fix: the router renames the FROM name alone, so its
        // own name was "no such column" and main's was taken).
        #[cfg(feature = "sql")]
        let (m, s) = if self.db == 2 {
            (&b"sqlite_temp_master"[..], &b"sqlite_temp_schema"[..])
        } else {
            (&b"sqlite_master"[..], &b"sqlite_schema"[..])
        };
        #[cfg(not(feature = "sql"))]
        let (m, s) = (b"sqlite_master", b"sqlite_schema");
        eq_ci(self.qualifier.as_slice(), q) || (self.schema_table && (eq_ci(q, m) || eq_ci(q, s)))
    }

    /// Whether `name` is one of this source's USING columns.
    pub fn uses(&self, name: &[u8]) -> bool {
        self.using.iter().any(|u| eq_ci(u.as_slice(), name))
    }

    /// The resolved reference to this source's column `ci`
    /// (source `si` of `group`): the rowid for the rowid-alias
    /// column, else the flat slot.
    pub fn column_ref(&self, group: &ScopeGroup, si: usize, ci: usize) -> RExpr {
        let r = if Some(ci) == self.rowid_alias {
            RExpr::Rowid(group.first_src + si)
        } else {
            let aff = self
                .columns
                .as_slice()
                .get(ci)
                .map_or(Affinity::Blob, |c| c.1);
            RExpr::Column(
                group.offsets.as_slice().get(si).copied().unwrap_or(0) + ci,
                aff,
                if self.registers {
                    None
                } else {
                    Some(self.colls.as_slice().get(ci).copied().unwrap_or_default())
                },
            )
        };
        // A `json_each` key / value / atom / json column decodes
        // from its call's document when read (the row holds a
        // handle, `json::TvfDocs`), and a value keeps the JSON
        // subtype of a container (v0.16, `json`;
        // `json::Op::EachValue`, which reads the `type` column too).
        #[cfg(feature = "json")]
        if self.json_tvf != 0
            && matches!(ci, 0 | 1 | 3 | 8)
            && let RExpr::Column(slot, ..) = r
        {
            let base = slot.saturating_sub(ci);
            let mut a = AVec::new();
            a.push(r);
            let op = if ci == 0 {
                crate::json::Op::EachKey
            } else if ci == 8 {
                crate::json::Op::EachJson
            } else {
                a.push(RExpr::Column(
                    base + 2,
                    Affinity::Blob,
                    Some(Coll::default()),
                ));
                crate::json::Op::EachValue
            };
            return RExpr::Scalar(
                ScalarFn::Json(crate::json::JsonFn {
                    op,
                    blob: self.json_tvf & 4 != 0,
                }),
                a,
            );
        }
        #[cfg(feature = "json")]
        if self.marked.iter().any(|m| *m == ci) {
            return crate::jsub::wrap(crate::json::Op::Unmark, false, r);
        }
        // A register reads as `+value`: no comparison affinity.
        if self.registers {
            RExpr::Pos(Box::new(r))
        } else {
            r
        }
    }

    /// The index of this source's column named `name`, if any.
    pub fn column_index(&self, name: &[u8]) -> Option<usize> {
        self.columns
            .iter()
            .position(|(c, _)| eq_ci(c.as_slice(), name))
    }

    /// Whether column `ci` is a table-valued function's or virtual
    /// table's hidden one, which `*` and NATURAL leave out (v0.16).
    #[cfg_attr(
        not(any(feature = "json", feature = "vtab")),
        allow(unused_variables, clippy::unused_self)
    )]
    #[inline]
    pub fn is_hidden(&self, ci: usize) -> bool {
        #[cfg(feature = "json")]
        if self.json_tvf != 0 && ci >= crate::json::TVF_VISIBLE {
            return true;
        }
        #[cfg(feature = "vtab")]
        if self.vt_visible != 0 && ci >= self.vt_visible {
            return true;
        }
        false
    }
}

/// One level of name-resolution scope (v0.6): a query's own FROM
/// sources, with absolute slot offsets into the (possibly
/// combined outer ++ inner) evaluation row and the absolute
/// index of its first source in that row's `rowids`. Subquery
/// planning stacks these: the subquery's own group is resolved
/// first, then enclosing groups nearest-first — SQLite's
/// shadowing rule.
#[derive(Debug, Clone)]
pub struct ScopeGroup {
    pub sources: AVec<SourceDesc>,
    pub offsets: AVec<usize>,
    pub first_src: usize,
    /// Result-column aliases visible in this scope (v0.16,
    /// `sql`): `(alias, resolved item)`. Filled after the
    /// result list is resolved, so WHERE / ON / GROUP BY /
    /// HAVING / ORDER BY expressions — and subqueries inside
    /// them — may name an alias; an unqualified name that no
    /// source of this group has resolves to the first alias
    /// spelled the same, before any enclosing scope (the pin's
    /// `lookupName` order). Empty while the result list itself
    /// resolves: there an alias is "no such column".
    pub aliases: AVec<(AVec<u8>, RExpr)>,
    /// Whether an aggregate in a subquery that references this
    /// group's columns may belong to it (v0.16 review fix). False
    /// for a RETURNING list's row and an upsert's `excluded`
    /// row: the pin's owner search never stops at those, so
    /// `RETURNING (SELECT max(t.a) FROM u)` aggregates inside
    /// the subquery (9 for a one-row insert of a = 9).
    pub agg_owner: bool,
    /// The window state of this group's SELECT core (v0.16,
    /// `window`).
    #[cfg(feature = "window")]
    pub win: WinScope,
    /// While this group's SELECT core resolves an ORDER BY the pin
    /// never codes (v0.17 review fix, `sql`; see `late`): `Some`,
    /// holding the first error the pin would raise only in code
    /// generation. `None` otherwise.
    #[cfg(feature = "sql")]
    pub late: core::cell::Cell<Option<Option<SchemaKind>>>,
}

/// What window calls a SELECT core's resolution may make (v0.16,
/// `window`): its WINDOW clause, whether calls are allowed where
/// resolution stands (its result list and ORDER BY, outside any
/// aggregate's or window call's own clauses — the pin's
/// `NC_AllowWin`), and the next call's slot.
#[cfg(feature = "window")]
#[derive(Debug, Clone, Default)]
pub struct WinScope {
    pub defs: AVec<(crate::arena::ABytes, crate::sql::ast::WindowDef)>,
    pub ok: core::cell::Cell<bool>,
    pub next: core::cell::Cell<usize>,
}

impl ScopeGroup {
    /// A scope group with no aliases.
    #[inline(never)]
    pub fn new(sources: AVec<SourceDesc>, offsets: AVec<usize>, first_src: usize) -> ScopeGroup {
        ScopeGroup {
            sources,
            offsets,
            first_src,
            aliases: AVec::new(),
            agg_owner: true,
            #[cfg(feature = "window")]
            win: WinScope::default(),
            #[cfg(feature = "sql")]
            late: core::cell::Cell::new(None),
        }
    }

    /// One past the last absolute column slot / rowid source
    /// this group occupies (v0.16). A subquery planned inside
    /// these scopes numbers its own slots from the largest end
    /// over them — the same as summing widths when the groups
    /// tile the row from slot 0, and still right for a group
    /// that starts later (an UPDATE ... FROM clause's own scope
    /// sits after the target's columns).
    pub fn end(&self) -> (usize, usize) {
        let slots = match (
            self.offsets.as_slice().last(),
            self.sources.as_slice().last(),
        ) {
            (Some(o), Some(s)) => o + s.columns.len(),
            _ => 0,
        };
        (slots, self.first_src + self.sources.len())
    }

    /// The `end` over a stack of scope groups (v0.16).
    pub fn stack_end(groups: &[ScopeGroup]) -> (usize, usize) {
        groups.iter().fold((0, 0), |(w, s), g| {
            let (gw, gs) = g.end();
            (w.max(gw), s.max(gs))
        })
    }

    /// Total flat column slots across this group's sources.
    pub fn width(&self) -> usize {
        self.sources.iter().map(|s| s.columns.len()).sum()
    }
}

/// One FROM source of a planned subquery (v0.6): the executor's
/// view (root page + read rules), mirroring the session's query
/// `SourcePlan` but self-contained so a `SubPlan` can nest.
#[derive(Debug)]
pub struct SubSource {
    pub root: u32,
    pub kind: crate::sql::JoinKind,
    pub on: Option<RExpr>,
    pub rowid_alias: Option<usize>,
    pub ncols: usize,
    pub affs: AVec<Affinity>,
    pub defaults: AVec<OwnedValue>,
    /// A derived table (v0.9): when `Some`, the source's rows
    /// are this subplan's result (executed against the outer
    /// row at materialisation time; `root` is unused). The
    /// subplan was planned against the enclosing scopes only —
    /// SQLite has no LATERAL, so a FROM subquery cannot see its
    /// sibling sources (pin-verified: `FROM t, (SELECT t.a) s`
    /// is "no such column").
    pub derived: Option<Box<SubPlan>>,
    /// The table's generated columns (v0.16): VIRTUAL ones are
    /// absent from the record and computed as each row is read.
    pub gcols: Option<Box<crate::rules::GenCols>>,
    /// A recursive CTE's recursive reference (v0.16, `sql`): when
    /// non-zero, the source's one row is the row the CTE's queue
    /// last gave up (`RecInfo::id`); `root` is unused.
    #[cfg(feature = "sql")]
    pub rec: u32,
    /// A `json_each` / `json_tree` source (v0.16, `json`): its kind
    /// (`json::tvf_kind`, with `TVF_LATERAL` when its arguments
    /// read a source to its left), 0 for any other source. Its
    /// `derived` plan is a placeholder whose one VALUES row holds
    /// the resolved arguments, so every plan walker (correlation,
    /// shifts, aggregates, subqueries) sees them.
    #[cfg(any(feature = "json", feature = "vtab"))]
    pub tvf: u8,
    /// A lateral JSON table-valued source's (v0.16, `json`): the
    /// slots of the sources before it that nothing but its
    /// arguments reads, as distances back from its own first slot
    /// (so a plan shifted whole keeps them). The join clears them
    /// once the call has run, so the rows it makes do not each
    /// carry a copy of the document (`FROM t, json_each(t.j)`).
    #[cfg(any(feature = "json", feature = "vtab"))]
    pub tvf_dead: AVec<usize>,
    /// A virtual table (v0.16, `vtab`): its module and plan; `tvf`
    /// is then `TVF_VTAB` (with `TVF_LATERAL` when a filter argument
    /// reads a source to its left).
    #[cfg(feature = "vtab")]
    pub vt: Option<Box<crate::vtab::VtSrc>>,
    /// The source's index access path (v0.16, `expr_index`): the
    /// rows an index or the rowid B-tree finds, in its order; `None`
    /// scans the table in rowid order.
    #[cfg(feature = "expr_index")]
    pub access: Option<Box<crate::xplan::IdxAccess>>,
    /// The source's `INDEXED BY` / `NOT INDEXED` (v0.16,
    /// `expr_index`), which the access planner obeys.
    #[cfg(feature = "expr_index")]
    pub hint: Hint,
    /// The table is the TEMP database's (v0.16, `sql`): a main
    /// statement reads it there (`root` is a temp page).
    #[cfg(feature = "sql")]
    pub temp: bool,
    /// The table is another database's (v0.16, `attach`): 1 + its
    /// index in the connection's external sources (with `temp` set,
    /// so it is scanned in rowid order, never through an index); 0
    /// for none.
    #[cfg(feature = "attach")]
    pub ext: u16,
    /// EXPLAIN QUERY PLAN's names for the source (v0.16, `explain`):
    /// as a loop (`SCAN x`: the alias, else the `[schema.]` table,
    /// view or CTE name) and as a subquery the statement computes
    /// (`MATERIALIZE x`: the view's or CTE's name, else the alias),
    /// empty for an unnamed FROM subquery (`(subquery-n)`); and what
    /// its natural order delivers.
    #[cfg(feature = "explain")]
    pub eqp: EqpInfo,
    /// A semi-join source (v0.17, `planner`; the pin's `existsToJoin`
    /// of an `EXISTS` term, `SEARCH t EXISTS`): for each combination
    /// of the sources before it, its loop stops at the first of its
    /// rows that makes a joined row.
    #[cfg(feature = "planner")]
    pub exists: bool,
    /// A multi-row VALUES the pin reads as its reader's own `N-ROW
    /// VALUES CLAUSE` source (v0.17, `planner`; `FromSource::vflat`):
    /// `derived` holds its rows, and the join planner orders it with
    /// the other sources, with no index (an automatic one aside) and
    /// the pin's default estimate of 1,048,576 rows.
    #[cfg(feature = "planner")]
    pub vclause: bool,
    /// A RIGHT / FULL JOIN's right side (v0.17, `planner`): the access
    /// path its no-match rows are read through once the join is done
    /// (the pin's `sqlite3WhereRightJoinLoop`, a loop of its own over
    /// the WHERE clause's terms; its probes read the sources before it
    /// as NULL rows). `None` scans the table.
    #[cfg(feature = "planner")]
    pub unmatched: Option<Box<crate::xplan::IdxAccess>>,
    /// Its rows may be NULL ones by the joins as written, whatever the
    /// WHERE clause made of them (the pin's `EP_CanBeNull`).
    #[cfg(feature = "planner")]
    pub nullable: bool,
}

/// Written out, not derived: a derived `clone` is `#[inline]`, so the
/// library and each crate that uses it got a copy of its own (v0.17 size
/// pass).
#[allow(clippy::clone_on_copy)]
impl Clone for SubSource {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            kind: self.kind.clone(),
            on: self.on.clone(),
            rowid_alias: self.rowid_alias.clone(),
            ncols: self.ncols.clone(),
            affs: self.affs.clone(),
            defaults: self.defaults.clone(),
            derived: self.derived.clone(),
            gcols: self.gcols.clone(),
            #[cfg(feature = "sql")]
            rec: self.rec.clone(),
            #[cfg(any(feature = "json", feature = "vtab"))]
            tvf: self.tvf.clone(),
            #[cfg(any(feature = "json", feature = "vtab"))]
            tvf_dead: self.tvf_dead.clone(),
            #[cfg(feature = "vtab")]
            vt: self.vt.clone(),
            #[cfg(feature = "expr_index")]
            access: self.access.clone(),
            #[cfg(feature = "expr_index")]
            hint: self.hint.clone(),
            #[cfg(feature = "sql")]
            temp: self.temp.clone(),
            #[cfg(feature = "attach")]
            ext: self.ext.clone(),
            #[cfg(feature = "explain")]
            eqp: self.eqp.clone(),
            #[cfg(feature = "planner")]
            exists: self.exists.clone(),
            #[cfg(feature = "planner")]
            vclause: self.vclause.clone(),
            #[cfg(feature = "planner")]
            unmatched: self.unmatched.clone(),
            #[cfg(feature = "planner")]
            nullable: self.nullable.clone(),
        }
    }
}

/// What EXPLAIN QUERY PLAN says of a FROM source (v0.16, `explain`;
/// `SubSource::eqp`).
#[cfg(feature = "explain")]
#[derive(Debug, Clone, Default)]
pub struct EqpInfo {
    pub scan: AVec<u8>,
    pub mat: AVec<u8>,
    /// Where its columns start in the query row.
    pub base: usize,
    /// A table read in its own order (no access path): how many
    /// ORDER BY / GROUP BY terms that order delivers, and whether it
    /// brings a DISTINCT's equal rows together (`xplan::natural_sat`).
    pub natural: usize,
    pub nat_distinct: bool,
    /// The first loop of a join the pin's planner ordered (v0.17,
    /// `planner`): `natural` / `nat_distinct` then say what the
    /// whole join delivers.
    #[cfg(feature = "planner")]
    pub joined: bool,
    /// A LEFT JOIN that changes no row (the pin's `whereOmitNoopJoin`:
    /// DISTINCT or a one-row loop, its table read nowhere but its own
    /// ON clause): EXPLAIN QUERY PLAN leaves it out, as the pin's
    /// plan does (hipp still runs it; v0.17, `planner`).
    #[cfg(feature = "planner")]
    pub omit: bool,
    /// The sources (by position) whose Bloom filter lines EXPLAIN
    /// QUERY PLAN prints before this loop's (v0.17, `planner`: the
    /// pin builds them together, `sqlite3ConstructBloomFilter`).
    #[cfg(feature = "planner")]
    pub bloom_lines: u64,
    /// The core is a min() / max() query the pin optimises (v0.17,
    /// `planner`; `WHERE_ORDERBY_MIN` / `_MAX`): 1, every loop
    /// prints `SEARCH`; 2, and the loops deliver the argument's order
    /// (a `f(DISTINCT)` sorter is not needed).
    #[cfg(feature = "planner")]
    pub minmax: u8,
    /// Its place in the FROM clause, plus one, once the join planner
    /// reordered the sources (v0.17, `planner`; 0 before): the pin
    /// codes FROM subqueries, and decides co-routine or
    /// materialization, in FROM-clause order.
    #[cfg(feature = "planner")]
    pub from_pos: u16,
    /// The number after its source index (`RExpr::Rowid`), once the
    /// join planner placed it (`planner`; 0 before).
    #[cfg(feature = "planner")]
    pub src_end: usize,
}

/// A resolved `INDEXED BY` / `NOT INDEXED` clause (v0.16, `sql`):
/// any access path, only the index rooted at the page given, or no
/// index at all (rowid lookups stay).
#[cfg(feature = "sql")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Hint {
    #[default]
    Any,
    By(u32),
    Not,
}

/// `SubSource::tvf`: the arguments read a FROM source to the left,
/// so the rows are computed per row of the sources before it.
#[cfg(any(feature = "json", feature = "vtab"))]
pub const TVF_LATERAL: u8 = 0x80;

/// `SubSource::tvf` of a JSON table-valued source (v0.17, `json`): its
/// JSON argument is an IN constraint's values (`json_tvf_in`); shifted
/// by one, its root argument.
#[cfg(feature = "json_constraints")]
pub const TVF_IN: u8 = 0x10;

/// `SubSource::tvf` of a virtual-table source (v0.16, `vtab`).
#[cfg(feature = "vtab")]
pub const TVF_VTAB: u8 = 0x40;

/// A recursive common table expression's shape (v0.16, `sql`),
/// carried by its `SubPlan`: compound tails from index `split - 1`
/// on are the recursive SELECTs, the plan's head and the tails
/// before them the setup. `comp_order` / `limit` / `offset` are
/// the CTE's own ORDER BY (the queue order) and row window.
#[cfg(feature = "sql")]
#[derive(Debug, Clone, Copy)]
pub struct RecInfo {
    pub split: usize,
    /// UNION (rows seen before are dropped) rather than UNION ALL.
    pub union: bool,
    /// The id the recursive references read (`SubSource::rec`).
    pub id: u32,
}

/// A planned subquery (v0.6): a full SELECT planned against the
/// combined scope (enclosing sources ++ its own). Its
/// expressions index the combined evaluation row, so executing
/// it for one outer row is: scan its own sources, join them onto
/// the outer row, project. Nested subqueries nest as further
/// `RExpr` subquery nodes inside these expressions.
#[derive(Debug)]
pub struct SubPlan {
    pub sources: AVec<SubSource>,
    pub items: AVec<RExpr>,
    pub filter: Option<RExpr>,
    pub group_by: AVec<RExpr>,
    pub having: Option<RExpr>,
    pub order_by: AVec<(RExpr, SortOrder)>,
    pub distinct: bool,
    /// LIMIT / OFFSET (v0.16: resolved expressions — planned
    /// against an empty scope, so never correlated — evaluated
    /// once per execution with the pin's `MustBeInt` rule; see
    /// `limit_int`).
    pub limit: Option<RExpr>,
    pub offset: Option<RExpr>,
    pub has_agg: bool,
    /// Compound tail (v0.9): `(op, core plan)` pairs applied
    /// left to right after this plan's own core. Each tail plan
    /// is a single core (its own `compound` empty). When this
    /// is non-empty, `order_by` is empty and `comp_order`
    /// carries the compound's ORDER BY instead; `limit` /
    /// `offset` apply to the combined result.
    pub compound: AVec<(crate::sql::CompoundOp, Box<SubPlan>)>,
    /// A VALUES core (v0.9): resolved rows to produce in place
    /// of a source scan (sources/items are empty). Each row was
    /// resolved against the combined (enclosing ++ own) scope,
    /// so evaluating a row for an outer row yields its values.
    pub values: AVec<AVec<RExpr>>,
    /// Compound ORDER BY (v0.9): `(output column, descending)`
    /// pairs, resolved at plan time from the statement's ORDER
    /// BY terms — an output ordinal or a column name some
    /// constituent core matches (the session's `CompKeys`).
    pub comp_order: AVec<(usize, SortOrder)>,
    /// The compound ORDER BY names a collation (`COLLATE`) and an
    /// operator is not UNION ALL (v0.17, #58): the pin rewrites the
    /// compound as a FROM subquery sorted afterwards
    /// (`convertCompoundSelectToSubquery`), so no merge stops at its
    /// LIMIT.
    #[cfg(feature = "sql")]
    pub comp_sub: bool,
    /// The cores one flattened reader became (`SelectStmt::nest`).
    #[cfg(feature = "planner")]
    pub nest: AVec<(usize, usize)>,
    /// The FROM subquery as written, when a core of it reads a merged
    /// subquery: to plan it again once the columns its reader
    /// leaves unread are known (`session::flatten`).
    #[cfg(feature = "planner")]
    pub written: Option<Box<crate::sql::FromSource>>,
    /// Its rows are read last to first (`wherePathMatchSubqueryOB`): a
    /// materialization whose own ORDER BY is the reader's reversed.
    #[cfg(feature = "planner")]
    pub backwards: bool,
    /// Result column names (v0.9), parallel to the core's
    /// output width: alias if written, else the column name
    /// for a direct column reference, else the expression's
    /// source text; a VALUES core's are `column1`, `column2`,
    /// ... (all pin-verified). Consumed by derived-table
    /// planning.
    pub result_names: AVec<AVec<u8>>,
    /// The core's VIRTUAL generated columns that may have the JSON
    /// subtype where a result item is read (`jsub::gen_cols`).
    #[cfg(feature = "json")]
    pub gen_slots: crate::jsub::GenSlots,
    /// Result column comparison affinities (v0.9), parallel to
    /// `result_names`: `Some` when the result item is a direct
    /// column reference, CAST, or rowid (the affinity it
    /// carries into an enclosing comparison / a derived
    /// table's column), else `None`.
    pub result_affs: AVec<Option<Affinity>>,
    /// Whether each result item was written with an `AS` alias
    /// (v0.16), parallel to `result_names`: CREATE TABLE ... AS
    /// SELECT names an unaliased column reference by the
    /// table's own column name, not its spelling here.
    pub result_named: AVec<bool>,
    /// Plan-node identity (v0.13): unique across every
    /// `SubPlan` planned in this process, assigned by the
    /// session planner. Clones keep the id, which is what
    /// makes a plan node recognisable across the executor's
    /// per-execution plan clones. `0` is never assigned.
    pub id: usize,
    /// Uncorrelated at plan time (v0.13): no expression in
    /// this plan — its own cores, nested subqueries, derived
    /// sources, VALUES rows, compound tails — references a
    /// column slot or rowid source belonging to any enclosing
    /// scope (see `plan_is_uncorrelated`). The executor may
    /// execute such a plan once per statement and cache the
    /// result; the pinned oracle fixes an uncorrelated
    /// subquery's value for the whole statement (probed:
    /// `UPDATE t SET a = (SELECT sum(a) FROM t)` yields the
    /// pre-statement sum on every row).
    pub uncorrelated: bool,
    /// The result column a scalar subquery yields (v0.16): 0,
    /// except for the parts of a multi-column scalar subquery
    /// used as a row value (`(SELECT a, b) = (1, 2)`, `SET (a,
    /// b) = (SELECT ...)`), where part `i` is a copy of the plan
    /// yielding column `i` of the first row.
    pub scalar_col: usize,
    /// A recursive CTE (v0.16, `sql`; see `RecInfo`).
    #[cfg(feature = "sql")]
    pub rec: Option<RecInfo>,
    /// The shared materialization this derived table's rows come
    /// from (v0.16 review fix, `sql`; `CteUse::mat`): non-zero when
    /// every derived table with this id reads one result, computed
    /// once per statement execution. Set only on an uncorrelated
    /// plan.
    #[cfg(feature = "sql")]
    pub mat: u32,
    /// The result columns a FROM subquery's reader sees with REAL
    /// affinity (v0.17 review fix, ungated `sql`): the pin's
    /// `OP_RealAffinity` on a subquery column whose affinity
    /// (`rules::compound_affinity`) is REAL, so an integer from
    /// another compound core reads as a real. Empty except on a
    /// derived table the pin does not flatten (`Connection::plan_derived_source`).
    #[cfg(feature = "sql")]
    pub real_cols: AVec<usize>,
    /// A multi-row VALUES core the pin reads as a UNION ALL chain
    /// (`SelectStmt::vchain`; v0.17 review fix, `sql`).
    #[cfg(feature = "sql")]
    pub vchain: bool,
    /// The result columns an ORDER BY term written as an ordinal or
    /// an alias under COLLATE names (v0.17, `sql`): the pin's
    /// `resolveOrderGroupBy` strips the COLLATE before it sets
    /// `iOrderByCol`, so the term is that column for a reader's
    /// `wherePathMatchSubqueryOB` (`ORDER BY 1 COLLATE BINARY`).
    #[cfg(feature = "sql")]
    pub ob_refs: AVec<usize>,
    /// What a parenthesised join's columns stand for (v0.17,
    /// `nested_from`; `SourceDesc::nest`).
    #[cfg(feature = "nested_from")]
    pub cols_in: AVec<crate::nested::Nest>,
    /// The pin's select number of this core (v0.16, `explain`;
    /// `SelectStmt::sel`), what EXPLAIN QUERY PLAN prints.
    #[cfg(feature = "explain")]
    pub sel: u32,
    /// The names a view or CREATE TABLE ... AS gives the result
    /// columns (`result_col_names`), recorded before the query
    /// flattener merged a FROM subquery into the core (v0.17,
    /// `planner`: the pin names them before it flattens); empty when
    /// nothing was merged.
    #[cfg(feature = "planner")]
    pub view_names: AVec<AVec<u8>>,
    /// A derived table's `CteUse::is_cte`, `lazy` and `grp` (v0.17
    /// review fix, `planner`): what the unused-column omission and
    /// the pin's reuse of a materialization need to know of it.
    #[cfg(feature = "planner")]
    pub is_cte: bool,
    #[cfg(feature = "planner")]
    pub lazy: bool,
    #[cfg(feature = "planner")]
    pub grp: u32,
    /// An IN subquery the pin runs for a vector IN loop on its
    /// reader's index (v0.17 review fix, `planner`;
    /// `Connection::mark_in_loops`): never read from its table in
    /// place (`xindex::in_index_pick`), its ORDER BY runs.
    #[cfg(feature = "planner")]
    pub in_loop: bool,
    /// The core's WHERE output estimate (v0.17, `planner`; the pin's
    /// `sqlite3WhereOutputRowCount`, from which a FROM subquery's
    /// `nSelectRow` follows: `join::sub_rows`), a LogEst; -1 when the
    /// planner made none.
    #[cfg(feature = "planner")]
    pub nrow: i32,
}

/// Written out, not derived: a derived `clone` is `#[inline]`, so the
/// library and each crate that uses it got a copy of its own (v0.17 size
/// pass).
#[allow(clippy::clone_on_copy)]
impl Clone for SubPlan {
    fn clone(&self) -> Self {
        Self {
            sources: self.sources.clone(),
            items: self.items.clone(),
            filter: self.filter.clone(),
            group_by: self.group_by.clone(),
            having: self.having.clone(),
            order_by: self.order_by.clone(),
            distinct: self.distinct.clone(),
            limit: self.limit.clone(),
            offset: self.offset.clone(),
            has_agg: self.has_agg.clone(),
            compound: self.compound.clone(),
            values: self.values.clone(),
            comp_order: self.comp_order.clone(),
            #[cfg(feature = "sql")]
            comp_sub: self.comp_sub.clone(),
            #[cfg(feature = "planner")]
            nest: self.nest.clone(),
            #[cfg(feature = "planner")]
            written: self.written.clone(),
            #[cfg(feature = "planner")]
            backwards: self.backwards.clone(),
            result_names: self.result_names.clone(),
            #[cfg(feature = "json")]
            gen_slots: self.gen_slots.clone(),
            result_affs: self.result_affs.clone(),
            result_named: self.result_named.clone(),
            id: self.id.clone(),
            uncorrelated: self.uncorrelated.clone(),
            scalar_col: self.scalar_col.clone(),
            #[cfg(feature = "sql")]
            rec: self.rec.clone(),
            #[cfg(feature = "sql")]
            mat: self.mat.clone(),
            #[cfg(feature = "sql")]
            real_cols: self.real_cols.clone(),
            #[cfg(feature = "sql")]
            vchain: self.vchain.clone(),
            #[cfg(feature = "sql")]
            ob_refs: self.ob_refs.clone(),
            #[cfg(feature = "nested_from")]
            cols_in: self.cols_in.clone(),
            #[cfg(feature = "explain")]
            sel: self.sel.clone(),
            #[cfg(feature = "planner")]
            view_names: self.view_names.clone(),
            #[cfg(feature = "planner")]
            is_cte: self.is_cte.clone(),
            #[cfg(feature = "planner")]
            lazy: self.lazy.clone(),
            #[cfg(feature = "planner")]
            grp: self.grp.clone(),
            #[cfg(feature = "planner")]
            in_loop: self.in_loop.clone(),
            #[cfg(feature = "planner")]
            nrow: self.nrow.clone(),
        }
    }
}

impl SubPlan {
    /// The plan's output width: a VALUES core's row length,
    /// else the item count.
    #[inline(never)]
    pub fn width(&self) -> usize {
        match self.values.as_slice().first() {
            Some(r) => r.len(),
            None => self.items.len(),
        }
    }
}

/// Whether expression `e` references any column slot below
/// `width` or any rowid source below `srcs` (v0.13). Slot and
/// source indices in resolved expressions are absolute
/// positions in the combined (enclosing ++ own) evaluation
/// row, so a reference below the threshold is exactly a
/// reference bound to an enclosing scope. Nested subquery
/// plans are walked with the same absolute threshold: their
/// interiors index the same combined row.
pub fn expr_refs_below(e: &RExpr, width: usize, srcs: usize) -> bool {
    expr_refs_range(e, &RefRange::below(width, srcs))
}

/// A band of the combined evaluation row (v0.16): column slots
/// `w.0..w.1` and rowid sources `s.0..s.1`.
#[derive(Debug, Clone, Copy)]
pub struct RefRange {
    pub w: (usize, usize),
    pub s: (usize, usize),
}

impl RefRange {
    /// Every slot below `width` and source below `srcs`.
    pub fn below(width: usize, srcs: usize) -> RefRange {
        RefRange {
            w: (0, width),
            s: (0, srcs),
        }
    }
    fn slot(&self, i: usize) -> bool {
        self.w.0 <= i && i < self.w.1
    }
    fn src(&self, i: usize) -> bool {
        self.s.0 <= i && i < self.s.1
    }
}

/// Whether expression `e` references a column slot or rowid
/// source inside band `r` (v0.16 generalisation of
/// `expr_refs_below`; the ON-clause forward-reference check
/// asks it for the band of the sources joined later). Nested
/// subquery plans are walked with the same absolute band:
/// their own sources lie past every band of the query that
/// contains them.
pub fn expr_refs_range(e: &RExpr, r: &RefRange) -> bool {
    let f = |x: &RExpr| expr_refs_range(x, r);
    match e {
        RExpr::Column(slot, ..) => r.slot(*slot),
        RExpr::Rowid(src) => r.src(*src),
        RExpr::SubScalar(p) | RExpr::SubExists(p) => plan_refs_range(p, r),
        RExpr::InSub(x, p, _) => f(x) || plan_refs_range(p, r),
        RExpr::Literal(_) | RExpr::AffLiteral(..) | RExpr::Raise(_) => false,
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => f(a) || f(b),
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => f(a),
        RExpr::InList(x, l, ..) => f(x) || l.iter().any(f),
        RExpr::Between(x, a, b, _) => f(x) || f(a) || f(b),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            base.as_ref().is_some_and(|b| f(b))
                || whens.iter().any(|(w, t)| f(w) || f(t))
                || otherwise.as_ref().is_some_and(|o| f(o))
        }
        RExpr::Scalar(_, args) | RExpr::Agg { args, .. } | RExpr::Win(_, args) => {
            args.iter().any(f)
        }
    }
}

/// Whether any part of plan `p` references a column slot
/// below `width` or a rowid source below `srcs` (v0.13):
/// its cores' items / filter / grouping / having / ordering,
/// its sources' ON expressions and derived subplans, its
/// VALUES rows, and its compound tails — recursively, with
/// the same absolute threshold throughout. (LIMIT / OFFSET
/// are planned against an empty scope of their own and can
/// reference nothing outside it, so they are not walked.)
pub fn plan_refs_below(p: &SubPlan, width: usize, srcs: usize) -> bool {
    plan_refs_range(p, &RefRange::below(width, srcs))
}

/// `plan_refs_below` over an arbitrary band (v0.16).
pub fn plan_refs_range(p: &SubPlan, r: &RefRange) -> bool {
    let f = |x: &RExpr| expr_refs_range(x, r);
    p.sources.iter().any(|s| {
        s.on.as_ref().is_some_and(f) || s.derived.as_ref().is_some_and(|d| plan_refs_range(d, r))
    }) || p.items.iter().any(f)
        || p.filter.as_ref().is_some_and(f)
        || p.group_by.iter().any(f)
        || p.having.as_ref().is_some_and(f)
        || p.order_by.iter().any(|(e, _)| f(e))
        || p.values.iter().any(|row| row.iter().any(f))
        || p.compound.iter().any(|(_, t)| plan_refs_range(t, r))
}

/// Whether plan `p`, planned against enclosing scopes that
/// occupy the first `outer_width` column slots and the first
/// `outer_srcs` rowid sources of the combined evaluation row,
/// is uncorrelated (v0.13): nothing in it is bound to an
/// enclosing scope, so its result is fixed for the whole
/// statement execution and may be computed once and cached.
pub fn plan_is_uncorrelated(p: &SubPlan, outer_width: usize, outer_srcs: usize) -> bool {
    !plan_refs_below(p, outer_width, outer_srcs) && !plan_has_foreign_agg(p)
}

/// The computed value of one subquery node for one outer row
/// (v0.6): a scalar / EXISTS result, or the first-column values
/// of an IN subquery's rows. The `Option<Affinity>` is the
/// result column's affinity when the subquery's single result
/// item is a direct column reference / CAST / rowid (v0.8 —
/// see `RExpr::AffLiteral`); EXISTS results and non-column
/// result items carry `None`.
#[derive(Debug, Clone)]
pub enum SubValue {
    One(OwnedValue, Option<Affinity>),
    Many(AVec<OwnedValue>, Option<Affinity>),
    /// The subquery failed with this evaluation error (v0.16
    /// review fix): raised only if evaluation reads it
    /// (`RExpr::Raise`).
    Fail(SchemaKind),
}

/// The affinity a subquery's single result item carries into
/// an enclosing comparison (v0.8): a direct column reference,
/// a rowid reference, or a CAST keeps its affinity; every
/// other expression shape has none.
pub fn result_affinity(plan: &SubPlan) -> Option<Affinity> {
    sub_col_affinity(plan, plan.scalar_col)
}

/// The comparison affinity column `j` of a subquery used as an
/// expression carries (a scalar subquery's value, an IN set):
/// the pin's `sqlite3ExprAffinity` of `pSelect->pEList`, i.e.
/// of the RIGHTMOST compound core (v0.16 review fix: hipp read
/// the leftmost, so `'1' IN (SELECT 1 UNION SELECT i FROM c)`
/// over INTEGER i was 0). A one-row VALUES core is its row; a
/// longer one is the pin's `sqlite3MultiValues` — a co-routine
/// with no affinity when every row is constant and the first
/// has none, else the UNION ALL chain, whose rightmost core is
/// the last row (the rule `core_colls` follows for collations).
pub fn sub_col_affinity(plan: &SubPlan, j: usize) -> Option<Affinity> {
    let core: &SubPlan = plan.compound.as_slice().last().map_or(plan, |(_, t)| t);
    let rows = core.values.as_slice();
    let Some(last) = rows.last() else {
        return core.items.as_slice().get(j).and_then(item_result_affinity);
    };
    let first = rows.first().map_or(&[][..], |r| r.as_slice());
    let coroutine = rows.len() > 1
        && rows.iter().all(|r| r.iter().all(is_constant))
        && first.iter().all(|e| item_result_affinity(e).is_none());
    if coroutine {
        return None;
    }
    last.as_slice().get(j).and_then(item_result_affinity)
}

/// The comparison affinity one resolved result item carries
/// (v0.9): the per-item form of `result_affinity`, used for
/// derived-table column affinities and compound metadata. A
/// VALUES core's items carry none.
pub fn item_result_affinity(r: &RExpr) -> Option<Affinity> {
    match r {
        // (A trigger's `new.rowid` keeps its INTEGER affinity: v0.17
        // review fix.)
        #[cfg(feature = "sql")]
        RExpr::Column(_, Affinity::None, _) | RExpr::AffLiteral(_, Some(Affinity::None), _) => None,
        RExpr::Column(_, aff, _) | RExpr::Cast(_, aff) | RExpr::AffLiteral(_, Some(aff), _) => {
            Some(*aff)
        }
        RExpr::Collate(x, ..) => item_result_affinity(x),
        RExpr::Rowid(_) => Some(Affinity::Integer),
        // A scalar subquery carries its own result's affinity
        // (v0.16 review fix: `(SELECT (SELECT i FROM c)) = '1'`
        // over INTEGER i was 0).
        RExpr::SubScalar(p) => result_affinity(p),
        #[cfg(feature = "json")]
        RExpr::Scalar(ScalarFn::Json(f), a) if f.op.is_wrapper() => {
            a.as_slice().first().and_then(item_result_affinity)
        }
        #[cfg(feature = "json")]
        RExpr::Scalar(ScalarFn::Json(f), _) => f.op.each_affinity(),
        _ => None,
    }
}

/// `item_result_affinity`, telling a FROM subquery's affinity-less
/// column (`Affinity::None`, the pin's `SQLITE_AFF_NONE`) from an
/// expression with none at all (its 0), as `okToChngToIN` does.
#[cfg(feature = "expr_index")]
pub(crate) fn raw_affinity(e: &RExpr) -> Option<Affinity> {
    match e {
        RExpr::Column(_, a, _) | RExpr::AffLiteral(_, Some(a), _) => Some(*a),
        _ => item_result_affinity(e),
    }
}

/// Whether a `column = v` term over a column of affinity `col` (None:
/// a FROM subquery's computed column) compares without converting the
/// column, so the term holds it to one value (the pin's
/// `wherePathSatisfiesOrderBy`: "an affinity conversion would be
/// required").
#[cfg(feature = "sql")]
pub fn holds_unconverted(col: Option<Affinity>, v: &RExpr) -> bool {
    item_result_affinity(v).is_none_or(|a| Some(a) == col)
}

/// A subquery node found in an expression, in substitution
/// traversal order (v0.6).
#[derive(Debug, Clone, Copy)]
pub enum SubKind<'x> {
    Scalar(&'x SubPlan),
    Exists(&'x SubPlan),
    /// The IN operator's left operand too (v0.17: which index the pin
    /// reads in place of the subquery, `xindex::in_index_pick`).
    In(&'x RExpr, &'x SubPlan),
}

pub(crate) fn is_rowid_name(b: &[u8]) -> bool {
    eq_ci(b, b"rowid") || eq_ci(b, b"oid") || eq_ci(b, b"_rowid_")
}

/// Try to resolve one column reference within a single scope
/// group (v0.6). Returns None when this group cannot answer the
/// reference at all (unqualified: no source has the column;
/// qualified: no source carries the qualifier), so the caller
/// may fall through to an enclosing scope. A group that *can*
/// answer — including with an ambiguity or a missing column on
/// a matched qualifier — answers definitively.
///
/// An unqualified name follows the pin's `lookupName` rules
/// (v0.16): real columns are matched across the group's
/// sources left to right; a later source that has the name
/// only as one of its USING (or NATURAL) columns does not make
/// it ambiguous — after an INNER / LEFT join the left-most
/// source keeps it, after a RIGHT join the right-most source
/// takes it, and a FULL join gathers every such side into
/// `coalesce(...)`. Only when no source has a real column so
/// named does `rowid` (or `oid` / `_rowid_`) bind to the one
/// source with a rowid — two such sources are ambiguous.
pub(crate) fn resolve_column_in_group<E>(
    group: &ScopeGroup,
    table: Option<&[u8]>,
    name: &[u8],
) -> Option<Result<RExpr, E>> {
    #[cfg(feature = "sql")]
    let r = group_column::<E>(group, table, name, 0);
    #[cfg(not(feature = "sql"))]
    let r = group_column::<E>(group, table, name);
    r
}

/// `resolve_column_in_group`, counting (v0.16, `sql`) only the
/// sources of database `db` when it is not 0 — a three-part name
/// `main.t.col` / `temp.t.col` (`SourceDesc::in_db`).
pub(crate) fn group_column<E>(
    group: &ScopeGroup,
    table: Option<&[u8]>,
    name: &[u8],
    #[cfg(feature = "sql")] db: u8,
) -> Option<Result<RExpr, E>> {
    // With a schema written, the temp schema table also answers to
    // main's names (the pin's `isValidSchemaTableName`).
    #[cfg(feature = "sql")]
    let named = |src: &SourceDesc, q: &[u8]| {
        (src.named(q)
            || (db != 0
                && src.db == 2
                && src.schema_table
                && (eq_ci(q, b"sqlite_master") || eq_ci(q, b"sqlite_schema"))))
            && src.in_db(db)
    };
    #[cfg(not(feature = "sql"))]
    let named = |src: &SourceDesc, q: &[u8]| src.named(q);
    // A qualified reference counts only the sources of that name
    // (v0.16 fix, ungated: `SELECT t.a FROM t, t` read the first t
    // where the pin reports "ambiguous column name"); a USING
    // column shared by two of them resolves as unqualified.
    let mut cnt = 0usize;
    let mut found: Option<RExpr> = None;
    let mut full: AVec<RExpr> = AVec::new();
    // The rowid columns of parenthesised joins the name matches (v0.17,
    // `nested_from`), and the source the last match is in.
    #[cfg(feature = "nested_from")]
    let (mut inner_rowids, mut last): (AVec<RExpr>, Option<usize>) = (AVec::new(), None);
    for (si, src) in group.sources.iter().enumerate() {
        #[cfg(feature = "nested_from")]
        if !src.nest.is_empty() {
            let mut hit = false;
            for (ci, c) in src.nest.iter().enumerate() {
                if !c.matches(table, name, db) {
                    continue;
                }
                let e = src.column_ref(group, si, ci);
                if c.kind == crate::nested::NestKind::Rowid {
                    inner_rowids.push(e);
                    continue;
                }
                if cnt > 0 {
                    if !src.uses(name) || last == Some(si) {
                        full.clear();
                    } else if !src.kind.pads_left() {
                        continue;
                    } else if !src.kind.pads_right() {
                        cnt = 0;
                        full.clear();
                    } else if let Some(prev) = found.take() {
                        full.push(prev);
                    }
                }
                cnt += 1;
                hit = true;
                found = Some(e);
                last = Some(si);
                if c.kind == crate::nested::NestKind::Using {
                    break;
                }
            }
            if hit || table.is_none() {
                continue;
            }
        }
        if let Some(q) = table
            && !named(src, q)
        {
            continue;
        }
        let Some(ci) = src.column_index(name) else {
            continue;
        };
        if cnt > 0 {
            if !src.uses(name) {
                // A second real column not joined by USING:
                // ambiguous (cnt passes 1, the coalesce is off).
                full.clear();
            } else if !src.kind.pads_left() {
                // INNER / LEFT join: the left-most side stays.
                continue;
            } else if !src.kind.pads_right() {
                // RIGHT join: the right-most side takes over.
                cnt = 0;
                full.clear();
            } else if let Some(prev) = found.take() {
                // FULL join: coalesce over both sides.
                full.push(prev);
            }
        }
        cnt += 1;
        found = Some(src.column_ref(group, si, ci));
        #[cfg(feature = "nested_from")]
        {
            last = Some(si);
        }
    }
    #[cfg(feature = "nested_from")]
    if cnt == 0
        && let Some(e) = inner_rowids.pop()
    {
        let tables = group
            .sources
            .iter()
            .any(|s| s.has_rowid && table.is_none_or(|q| named(s, q)));
        return Some(if tables || !inner_rowids.is_empty() {
            Err(Error::Schema {
                kind: SchemaKind::AmbiguousColumn,
            })
        } else {
            Ok(e)
        });
    }
    if let Some(q) = table
        && cnt == 0
    {
        // The qualifier matched no column: its rowid, or the
        // enclosing scopes — the pin's `lookupName` goes on there
        // (v0.16 fix: `SELECT (SELECT max(t.a) FROM u AS t) FROM t`
        // reads the outer t.a; hipp answered "no such column").
        // Two such sources with a rowid are ambiguous (v0.16
        // review fix: `SELECT t.rowid FROM t, t` read the first).
        if is_rowid_name(name) {
            let mut rowid: Option<RExpr> = None;
            for (si, src) in group.sources.iter().enumerate() {
                if named(src, q) && src.has_rowid {
                    if rowid.is_some() {
                        return Some(Err(Error::Schema {
                            kind: SchemaKind::AmbiguousColumn,
                        }));
                    }
                    rowid = Some(RExpr::Rowid(group.first_src + si));
                }
            }
            if let Some(r) = rowid {
                return Some(Ok(r));
            }
        }
        return None;
    }
    match (cnt, found) {
        (1, Some(e)) => Some(Ok(e)),
        (0, _) => {
            if !is_rowid_name(name) {
                return None;
            }
            let mut rowid: Option<RExpr> = None;
            for (si, src) in group.sources.iter().enumerate() {
                if src.has_rowid {
                    if rowid.is_some() {
                        return Some(Err(Error::Schema {
                            kind: SchemaKind::AmbiguousColumn,
                        }));
                    }
                    rowid = Some(RExpr::Rowid(group.first_src + si));
                }
            }
            rowid.map(Ok)
        }
        (n, Some(last)) if full.len() + 1 == n => {
            full.push(last);
            Some(Ok(RExpr::Scalar(ScalarFn::Coalesce, full)))
        }
        _ => Some(Err(Error::Schema {
            kind: SchemaKind::AmbiguousColumn,
        })),
    }
}

/// Resolve one column reference: the current query's sources
/// first, then enclosing scopes nearest-first (v0.6 subquery
/// shadowing). With no enclosing scopes this is exactly the
/// pre-v0.6 rule. v0.16: within each scope an unqualified name
/// no source has falls back to that scope's result-column
/// aliases (only filled under `sql`) before the next scope out.
fn resolve_column<E>(
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    table: Option<&[u8]>,
    name: &[u8],
    #[cfg(feature = "sql")] db: u8,
) -> Result<RExpr, E> {
    #[cfg(not(feature = "sql"))]
    for g in core::iter::once(cur).chain(enclosing.iter()) {
        if let Some(r) = resolve_column_in_group::<E>(g, table, name) {
            return r;
        }
    }
    #[cfg(feature = "sql")]
    for (depth, g) in core::iter::once(cur).chain(enclosing.iter()).enumerate() {
        if let Some(r) = group_column::<E>(g, table, name, db) {
            return r;
        }
        if table.is_none()
            && let Some((_, e)) = g.aliases.iter().find(|(a, _)| eq_ci(a.as_slice(), name))
        {
            // An alias of a window call outside the result list /
            // ORDER BY (or from a subquery): the pin's "misuse of
            // aliased window function" (v0.16, `window`).
            #[cfg(feature = "window")]
            if (depth > 0 || !cur.win.ok.get()) && crate::window::has_win(e) {
                return Err(Error::Schema {
                    kind: SchemaKind::MisusedWindow,
                });
            }
            if depth == 0 {
                return Ok(e.clone());
            }
            return alias_from_outer(e, cur, enclosing, depth);
        }
    }
    Err(Error::Schema {
        kind: SchemaKind::UnknownColumn,
    })
}

/// An alias of an enclosing query, referenced from a subquery
/// `depth` scopes in (v0.16, `sql`). The alias's resolved item
/// is reused, rebased onto the current evaluation row: its
/// column refs into its own scope (and further out) keep their
/// slots, but any subquery inside it was planned with its own
/// rows numbered after its home scope, while here those rows
/// are appended after every scope of `cur` / `enclosing` — so
/// slots and rowid sources at or past the home stack's end
/// move by the difference (review regression: they read the
/// nested subquery's columns, silently wrong rows).
///
/// An alias whose item holds an aggregate still names the
/// alias's own query's aggregate (one value per outer group):
/// every aggregate the item's query (or a query further out)
/// owns has its owner level raised by `depth`, so the owner
/// folds it per group and substitutes the value into this
/// subquery (`subst_owned_aggs`) — `HAVING (SELECT s) > 0`
/// over `sum(a) AS s` (v0.16 review fix: refused, and before
/// that the subquery re-aggregated its own rows). Where the
/// owner cannot aggregate (WHERE, GROUP BY) the planner then
/// reports the pin's misuse. An aggregate inside a subquery of the
/// item is that misuse anywhere (v0.17 fix): the pin does not raise
/// its level (`incrAggFunctionDepth` stops at a subquery).
#[cfg(feature = "sql")]
fn alias_from_outer<E>(
    e: &RExpr,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    depth: usize,
) -> Result<RExpr, E> {
    let home = ScopeGroup::stack_end(enclosing.get(depth.saturating_sub(1)..).unwrap_or(&[]));
    let (cw, cs) = cur.end();
    let (ew, es) = ScopeGroup::stack_end(enclosing);
    let by = (
        cw.max(ew).saturating_sub(home.0),
        cs.max(es).saturating_sub(home.1),
    );
    let mut out = e.clone();
    shift_expr(&mut out, home, by);
    let up = u8::try_from(depth).map_err(|_| Error::Unsupported)?;
    let mut misused = false;
    walk_aggs_mut(&mut out, 0, &mut |a, dd| {
        if let RExpr::Agg {
            lvl, marks, end, ..
        } = a
        {
            misused |= dd > 0 && *lvl >= dd && !marks.has(AggMarks::INERT);
            // The subqueries in its arguments moved with the rest.
            let (w, s) = if *lvl == 0 { home } else { to_slots(*end) };
            *end = slot_pair(w.saturating_add(by.0), s.saturating_add(by.1)).ok_or(())?;
            if *lvl >= dd {
                *lvl = lvl.checked_add(up).ok_or(())?;
                marks.set(AggMarks::ALIAS, true);
            }
        }
        Ok(false)
    })
    .map_err(|()| Error::Unsupported)?;
    if misused {
        return late::<E>(SchemaKind::MisusedAggregate, cur, enclosing);
    }
    Ok(out)
}

/// Move every column slot at or past `at.0` by `by.0` and every
/// rowid source at or past `at.1` by `by.1`, through nested
/// subquery plans (v0.16, `alias_from_outer`). (v0.17 fix, ungated: a
/// plan's access paths move too, so an alias of a joining subquery
/// read from another subquery no longer probes the wrong row.)
#[cfg(feature = "sql")]
pub(crate) fn shift_expr(e: &mut RExpr, at: (usize, usize), by: (usize, usize)) {
    remap_expr(e, &|i, rowid| {
        let (at, by) = if rowid { (at.1, by.1) } else { (at.0, by.0) };
        if i >= at { i.saturating_add(by) } else { i }
    });
}

/// Renumber every column slot and rowid source through `m` (v0.17,
/// `planner`): the join planner runs a core's sources in another
/// order than FROM's, and lays the joined row out in that order, so
/// every expression reading the core — through nested subqueries,
/// their sources' ON clauses, access paths and virtual-table
/// arguments — reads the new positions. `m` maps a slot (`false`) or
/// a rowid source (`true`) and leaves anything outside the core as it
/// is.
#[cfg(feature = "sql")]
pub(crate) fn remap_expr(e: &mut RExpr, m: &dyn Fn(usize, bool) -> usize) {
    match e {
        RExpr::Column(slot, ..) => *slot = m(*slot, false),
        RExpr::Rowid(src) => *src = m(*src, true),
        RExpr::SubScalar(p) | RExpr::SubExists(p) => remap_plan(p, m),
        RExpr::InSub(x, p, _) => {
            remap_expr(x, m);
            remap_plan(p, m);
        }
        RExpr::Literal(_) | RExpr::AffLiteral(..) | RExpr::Raise(_) => {}
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => {
            remap_expr(a, m);
            remap_expr(b, m);
        }
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => remap_expr(a, m),
        RExpr::InList(x, l, ..) => {
            remap_expr(x, m);
            for i in l.as_mut_slice() {
                remap_expr(i, m);
            }
        }
        RExpr::Between(x, a, b, _) => {
            remap_expr(x, m);
            remap_expr(a, m);
            remap_expr(b, m);
        }
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            for b in base.iter_mut().chain(otherwise.iter_mut()) {
                remap_expr(b, m);
            }
            for (w, t) in whens.as_mut_slice() {
                remap_expr(w, m);
                remap_expr(t, m);
            }
        }
        RExpr::Scalar(_, args) | RExpr::Agg { args, .. } | RExpr::Win(_, args) => {
            for a in args.as_mut_slice() {
                remap_expr(a, m);
            }
        }
    }
}

/// Whether `f` holds for any expression access path `a` evaluates:
/// its probes, IN-subquery probe sets and bounds, an automatic
/// index's keys, a MULTI-INDEX OR loop's branch conditions and their
/// access paths, and the min() / max() early-out's condition (v0.17
/// review fix; the parts `remap_access` and `walk_access_aggs_mut`
/// walk).
#[cfg(all(feature = "expr_index", feature = "vm"))]
pub(crate) fn any_access_expr(
    a: &crate::xplan::IdxAccess,
    f: &mut dyn FnMut(&RExpr) -> bool,
) -> bool {
    for p in a.eq.iter() {
        if p.vals.iter().any(&mut *f) || p.sub.as_ref().is_some_and(&mut *f) {
            return true;
        }
    }
    if a.lo.iter().chain(a.hi.iter()).any(|b| f(&b.e)) {
        return true;
    }
    #[cfg(feature = "planner")]
    {
        if let Some(x) = &a.auto
            && x.keys.iter().any(|k| f(&k.val))
        {
            return true;
        }
        if let Some(o) = &a.or {
            for sub in o.subs.iter() {
                if f(&sub.cond) || sub.acc.as_ref().is_some_and(|x| any_access_expr(x, f)) {
                    return true;
                }
            }
        }
        if let Some(x) = &a.first
            && f(&x.0)
        {
            return true;
        }
    }
    false
}

/// `remap_expr` over an access path's probes and bounds (v0.17).
#[cfg(feature = "expr_index")]
pub(crate) fn remap_access(a: &mut crate::xplan::IdxAccess, m: &dyn Fn(usize, bool) -> usize) {
    for p in a.eq.as_mut_slice() {
        for v in p.vals.as_mut_slice() {
            remap_expr(v, m);
        }
        if let Some(s) = &mut p.sub {
            remap_expr(s, m);
        }
    }
    for b in a.lo.iter_mut().chain(a.hi.iter_mut()) {
        remap_expr(&mut b.e, m);
    }
    #[cfg(feature = "planner")]
    {
        if let Some(x) = &mut a.auto {
            for k in x.keys.as_mut_slice() {
                remap_expr(&mut k.val, m);
            }
        }
        if let Some(o) = &mut a.or {
            for sub in o.subs.as_mut_slice() {
                remap_expr(&mut sub.cond, m);
                if let Some(x) = &mut sub.acc {
                    remap_access(x, m);
                }
            }
            o.base = m(o.base, false);
            o.src = m(o.src, true);
        }
        if let Some(f) = &mut a.first {
            remap_expr(&mut f.0, m);
            f.1 = m(f.1, false);
            f.2 = m(f.2, true);
        }
    }
}

/// `remap_expr` over every part of a plan that indexes the combined
/// row (v0.17): its sources' ON clauses, derived plans, access paths
/// and virtual-table OR branches, its expressions, VALUES rows and
/// compound tails.
#[cfg(feature = "sql")]
pub(crate) fn remap_plan(p: &mut SubPlan, m: &dyn Fn(usize, bool) -> usize) {
    for s in p.sources.as_mut_slice() {
        // (Where EXPLAIN QUERY PLAN finds the source's columns moves
        // with them: v0.17 review fix, an IN subquery's own index was
        // not found past a semi-join source.)
        #[cfg(feature = "explain")]
        {
            s.eqp.base = m(s.eqp.base, false);
            #[cfg(feature = "planner")]
            if let Some(k) = s.eqp.src_end.checked_sub(1) {
                s.eqp.src_end = m(k, true).saturating_add(1);
            }
        }
        if let Some(on) = &mut s.on {
            remap_expr(on, m);
        }
        if let Some(d) = &mut s.derived {
            remap_plan(d, m);
        }
        #[cfg(feature = "expr_index")]
        if let Some(a) = &mut s.access {
            remap_access(a, m);
        }
        #[cfg(feature = "planner")]
        if let Some(a) = &mut s.unmatched {
            remap_access(a, m);
        }
        #[cfg(feature = "fts5")]
        if let Some(vt) = &mut s.vt {
            for (_, _, args, _) in vt.ors.as_mut_slice() {
                for a in args.as_mut_slice() {
                    remap_expr(a, m);
                }
            }
        }
    }
    let exprs = p
        .items
        .as_mut_slice()
        .iter_mut()
        .chain(p.filter.iter_mut())
        .chain(p.group_by.as_mut_slice().iter_mut())
        .chain(p.having.iter_mut())
        .chain(p.order_by.as_mut_slice().iter_mut().map(|(e, _)| e));
    for e in exprs {
        remap_expr(e, m);
    }
    for row in p.values.as_mut_slice() {
        for e in row.as_mut_slice() {
            remap_expr(e, m);
        }
    }
    for (_, t) in p.compound.as_mut_slice() {
        remap_plan(t, m);
    }
}

/// Whether source `si` is a main table, or a subquery or CTE, whose
/// name no other such source with a column `n` shares: another
/// database's table of its name is told apart from it (v0.17 fix).
fn told_apart(cur: &ScopeGroup, si: usize, n: &[u8]) -> bool {
    #[cfg(feature = "sql")]
    {
        let srcs = cur.sources.as_slice();
        srcs.get(si).is_some_and(|src| {
            src.db == 0
                && srcs
                    .iter()
                    .filter(|s| {
                        s.db == 0
                            && s.named(src.qualifier.as_slice())
                            && s.column_index(n).is_some()
                    })
                    .count()
                    < 2
        })
    }
    #[cfg(not(feature = "sql"))]
    {
        let _ = (cur, si, n);
        false
    }
}

/// Source `si`'s column `ci` as `*` names it. With `several` sources
/// the pin expands `*` to `q.col` references, looked up like any other
/// (v0.16 fix, ungated): two sources of one name that share a column
/// make it ambiguous (`SELECT * FROM t, t`), or read the joined one
/// under USING (v0.17 fix: `SELECT t.* FROM t NATURAL LEFT JOIN t`
/// showed the right side's NULLs). The pin writes `schema.q.col` for a
/// table, so a main and a temp table of one name are told apart (v0.16
/// review fix).
pub(crate) fn own_column<E>(
    cur: &ScopeGroup,
    si: usize,
    ci: usize,
    several: bool,
    #[cfg(feature = "error_text")] at: (&Arena, Option<&[u8]>),
) -> Result<RExpr, E> {
    let unknown = Error::Schema {
        kind: SchemaKind::UnknownColumn,
    };
    let Some(src) = cur.sources.as_slice().get(si) else {
        return Err(unknown);
    };
    if several
        && !src.qualifier.is_empty()
        && let Some((n, _)) = src.columns.as_slice().get(ci)
        && !told_apart(cur, si, n.as_slice())
    {
        let q = Some(src.qualifier.as_slice());
        #[cfg(feature = "sql")]
        let r = group_column::<E>(cur, q, n.as_slice(), src.db);
        #[cfg(not(feature = "sql"))]
        let r = group_column::<E>(cur, q, n.as_slice());
        if let Some(r) = r {
            // The pin's message has the name it writes for the column.
            #[cfg(feature = "error_text")]
            if r.is_err() {
                let (db, q) = (src.db_name(), src.qualifier.as_slice());
                crate::error::say_ambiguous(at.0, at.1, &[db, q, n.as_slice()]);
            }
            return r;
        }
    }
    Ok(src.column_ref(cur, si, ci))
}

/// Expand `*` (`qual` None) or `q.*` over a scope group (v0.4;
/// USING-aware since v0.16, the pin's `selectExpander`) into
/// `(item, result name)` pairs; returns
/// whether any source matched (always true for `*` with
/// sources). For an unqualified `*`, a joined source's USING /
/// NATURAL columns are omitted — each shows once, at the
/// left-most source's position. Under an unqualified `*`, a
/// column of a source left of the FROM clause's last RIGHT /
/// FULL join that some later source names in USING expands to
/// the *unqualified* name, so it reads the joined value (the
/// right side after a RIGHT join, `coalesce(...)` after a FULL
/// one). `q.*` always reads `q`'s own columns (NULL on a row
/// another source contributed alone): CI against the 3.54.1 pin
/// (`SELECT a.* FROM a FULL JOIN b USING (id)` shows a NULL `id`
/// on the b-only rows); the 3.53 stand-in read the joined value
/// there too.
pub fn expand_star<E>(
    cur: &ScopeGroup,
    qual: Option<&[u8]>,
    out: &mut AVec<(RExpr, AVec<u8>)>,
    #[cfg(feature = "error_text")] at: (&Arena, Option<&[u8]>),
) -> Result<bool, E> {
    let srcs = cur.sources.as_slice();
    let last_right = srcs.iter().rposition(|s| s.kind.pads_left());
    let mut hit = false;
    for (si, src) in srcs.iter().enumerate() {
        #[cfg(feature = "nested_from")]
        let nested = !src.nest.is_empty();
        #[cfg(not(feature = "nested_from"))]
        let nested = false;
        if !nested {
            if let Some(q) = qual
                && !src.named(q)
            {
                continue;
            }
            hit = true;
        }
        for (ci, (cname, _)) in src.columns.iter().enumerate() {
            let n = cname.as_slice();
            if qual.is_none() && si > 0 && src.uses(n) {
                continue;
            }
            if src.is_hidden(ci) {
                continue;
            }
            // A parenthesised join answers for the sources inside; alone
            // in the FROM clause its columns are looked up by bare name,
            // as on the pin (one two sources share is ambiguous).
            #[cfg(feature = "nested_from")]
            if let Some(c) = src.nest.as_slice().get(ci) {
                if !c.shown(qual) {
                    continue;
                }
                hit = true;
                if srcs.len() == 1 {
                    let e = group_column::<E>(cur, None, n, 0).ok_or(Error::Schema {
                        kind: SchemaKind::UnknownColumn,
                    })?;
                    #[cfg(feature = "error_text")]
                    if e.is_err() {
                        crate::error::say_ambiguous(at.0, at.1, &[n]);
                    }
                    let e = e?;
                    out.push((e, cname.clone()));
                    continue;
                }
            }
            let joined = qual.is_none()
                && last_right.is_some_and(|r| si < r)
                && srcs
                    .get(si + 1..)
                    .is_some_and(|rest| rest.iter().any(|s| s.uses(n)));
            let e = if joined {
                match resolve_column_in_group::<E>(cur, None, n) {
                    Some(r) => r?,
                    None => src.column_ref(cur, si, ci),
                }
            } else {
                own_column::<E>(
                    cur,
                    si,
                    ci,
                    srcs.len() > 1,
                    #[cfg(feature = "error_text")]
                    at,
                )?
            };
            out.push((e, cname.clone()));
        }
    }
    Ok(hit)
}

fn literal_value(arena: &Arena, lit: Literal) -> OwnedValue {
    match lit {
        Literal::Null => OwnedValue::Null,
        Literal::Integer(i) => OwnedValue::Integer(i),
        Literal::Bool(b) => OwnedValue::Integer(i64::from(b)),
        Literal::Real(f) => OwnedValue::Real(f),
        Literal::Text(h) => {
            let mut v = AVec::new();
            v.extend_from_slice(handle_bytes(arena, h));
            OwnedValue::Text(v)
        }
        Literal::Blob(h) => {
            let mut v = AVec::new();
            v.extend_from_slice(handle_bytes(arena, h));
            OwnedValue::Blob(v)
        }
    }
}

/// The subquery planner callback (v0.6): given a subquery's
/// SELECT, the scope group of the query textually containing it,
/// and the enclosing scope groups (nearest first), produce its
/// plan. The session supplies the real planner; contexts that
/// cannot execute subqueries (constant folding) supply one that
/// fails with `Error::Unsupported`.
pub type SubPlanner<'p, E> =
    &'p mut dyn FnMut(&crate::sql::SelectStmt, &ScopeGroup, &[ScopeGroup]) -> Result<SubPlan, E>;

/// A scalar / EXISTS subquery reads at most its first row, and
/// the pin (`sqlite3CodeSubselect`) rewrites its `LIMIT X` to
/// `LIMIT (X <> 0)`, the `0` carrying NUMERIC affinity (v0.16,
/// `sql`): `LIMIT 2.5`, `LIMIT 'x'` or `LIMIT x'00'` become
/// `LIMIT 1` there instead of a datatype mismatch, `LIMIT '0'`
/// stays `LIMIT 0`, and a NULL limit still errors. OFFSET is
/// left alone, as are IN subqueries and derived tables.
///
/// Without a LIMIT of its own the subquery gets the pin's
/// implicit integer `LIMIT 1` (its UNION-with-LIMIT-1 shortcut is
/// the parser's `union_limit_one`; v0.16, CI against the
/// pin).
#[cfg(feature = "sql")]
fn first_row_limit(mut plan: SubPlan) -> SubPlan {
    plan.limit = Some(match plan.limit.take() {
        Some(x) => RExpr::Binary(
            BinOp::Ne,
            Box::new(x),
            Box::new(RExpr::AffLiteral(
                OwnedValue::Integer(0),
                Some(Affinity::Numeric),
                None,
            )),
        ),
        None => RExpr::Literal(OwnedValue::Integer(1)),
    });
    plan
}

/// `first_row_limit` without `sql`: a LIMIT is an integer
/// literal there, for which the `X <> 0` rewrite changes
/// nothing; the implicit `LIMIT 1` still applies.
#[cfg(not(feature = "sql"))]
fn first_row_limit(mut plan: SubPlan) -> SubPlan {
    if plan.limit.is_none() {
        plan.limit = Some(RExpr::Literal(OwnedValue::Integer(1)));
    }
    plan
}

/// Resolve a parser `Expr` against the FROM sources, with no
/// enclosing scope and no subquery support (v0.6 contexts that
/// plan subqueries call `resolve_scoped` directly). Aggregate
/// functions resolve to `RExpr::Agg` wherever they appear; the
/// planner decides where aggregates are legal.
pub fn resolve<E>(
    expr: &Expr,
    arena: &Arena,
    sources: &[SourceDesc],
    offsets: &[usize],
) -> Result<RExpr, E> {
    let mut srcs = AVec::new();
    for s in sources {
        srcs.push(s.clone());
    }
    let mut offs = AVec::new();
    for o in offsets {
        offs.push(*o);
    }
    let cur = ScopeGroup::new(srcs, offs, 0);
    let mut planner = |_: &crate::sql::SelectStmt,
                       _: &ScopeGroup,
                       _: &[ScopeGroup]|
     -> Result<SubPlan, E> { Err(Error::Unsupported) };
    resolve_scoped::<E>(expr, arena, &cur, &[], &mut planner)
}

/// Resolve a parser `Expr` against the current scope group plus
/// enclosing groups (nearest first), planning subqueries through
/// `planner` (v0.6). Column resolution shadows outward: the
/// current group answers first. A comparison or other collating
/// use of an unknown collation is the pin's code-generation error
/// "no such collation sequence" (v0.17, `coll_misses`; it waits in
/// an ORDER BY the pin never codes, `late`).
pub fn resolve_scoped<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    let r = resolve_node::<E>(expr, arena, cur, enclosing, planner)?;
    #[cfg(feature = "sql")]
    if coll_misses(&r) {
        late::<E>(SchemaKind::UnknownCollation, cur, enclosing)?;
    }
    Ok(r)
}

/// `resolve_scoped` for a WHERE clause: the terms that bound the rowid
/// are its seek, which compares integers, so the pin codes no comparison
/// and looks no collation up (`WHERE rowid = 1 COLLATE bogus`;
/// `planner`, without which that is an unknown collation's error).
/// `select` is a SELECT's clause, where one term beside others gives its
/// value to the rest (`propagateConstants`, which does look up).
#[cfg(feature = "planner")]
pub fn resolve_where<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    select: bool,
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    let r = resolve_node::<E>(expr, arena, cur, enclosing, planner)?;
    let alone = !select || !matches!(r, RExpr::Binary(BinOp::And, ..));
    let mut seen = 0;
    if where_misses(&r, alone, 0, &mut seen) || (seen > 4 && where_misses(&r, alone, 3, &mut 0)) {
        late::<E>(SchemaKind::UnknownCollation, cur, enclosing)?;
    }
    Ok(r)
}

/// `resolve_scoped`.
#[cfg(not(feature = "planner"))]
#[inline]
pub fn resolve_where<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    _select: bool,
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    resolve_scoped::<E>(expr, arena, cur, enclosing, planner)
}

/// `coll_misses` over a WHERE clause's terms, less the rowid's bounds
/// (`resolve_where`). `seen` holds the bounds found: 1 lower, 2 upper,
/// 4 equal; the pin seeks by the first of each, and by no other beside an
/// equality (`skip`: the bounds to leave out).
#[cfg(feature = "planner")]
fn where_misses(e: &RExpr, alone: bool, skip: u8, seen: &mut u8) -> bool {
    if let RExpr::Binary(BinOp::And, a, b) = e {
        let a = where_misses(a, alone, skip, seen);
        return where_misses(b, alone, skip, seen) || a;
    }
    let (x, bound) = match e {
        RExpr::Binary(op, x, v) if is_constant(v) && !coll_misses(v) => (
            x,
            match op {
                BinOp::Eq | BinOp::Is => 4,
                BinOp::Gt | BinOp::Ge => 1,
                BinOp::Lt | BinOp::Le => 2,
                _ => 0,
            },
        ),
        RExpr::Between(x, a, b, _) if is_constant(a) && is_constant(b) => (x, 3),
        _ => return coll_misses(e),
    };
    let mut x = &**x;
    while let RExpr::Collate(y, ..) = x {
        x = y;
    }
    let seek = bound & !skip != 0 && matches!(x, RExpr::Rowid(_)) && *seen & (bound | 4) == 0;
    *seen |= if seek { bound } else { 0 };
    let shared = !alone && matches!(e, RExpr::Binary(BinOp::Eq, ..));
    (!seek || shared) && coll_misses(e)
}

/// `resolve_scoped` where no aggregate of the query's own may stand: a
/// value or condition of a write, an ON clause, an operand of ATTACH
/// ("misuse of aggregate" on the pin).
#[inline(never)]
pub fn resolve_plain<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    let r = resolve_scoped::<E>(expr, arena, cur, enclosing, planner)?;
    no_agg(arena, expr, &r, false)?;
    Ok(r)
}

/// The error of an aggregate of the query's own in `r`, which `expr`
/// resolved to (`resolve_plain`; `coded`: as in `agg_misuse`).
pub fn no_agg<E>(arena: &Arena, expr: &Expr, r: &RExpr, coded: bool) -> Result<(), E> {
    if has_agg(r) {
        return Err(agg_misuse(arena, expr, &[], coded));
    }
    Ok(())
}

/// `resolve_scoped` with no collation looked up and no enclosing
/// scope (v0.17 review fix, `sql`): a CHECK, whose collations are
/// looked up only by the writes that code it (`TableRules::coded`).
#[cfg(feature = "sql")]
pub(crate) fn resolve_lazy<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    resolve_node::<E>(expr, arena, cur, &[], planner)
}

/// `resolve_node`, boxed: one copy of the box and the `?`.
#[inline(never)]
fn resolve_box<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<Box<RExpr>, E> {
    Ok(Box::new(resolve_node::<E>(
        expr, arena, cur, enclosing, planner,
    )?))
}

/// `resolve_scoped`'s recursion.
fn resolve_node<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    Ok(match expr {
        Expr::Literal(Literal::Bool(b)) => resolve_truth::<E>(*b, cur, enclosing)?,
        Expr::Literal(l) => RExpr::Literal(literal_value(arena, *l)),
        Expr::HexTooBig(offset, ..) => {
            #[cfg(feature = "error_text")]
            if let Expr::HexTooBig(_, (text, neg)) = expr {
                note_big_hex(arena, *text, *neg);
            }
            return Err(Error::Parse {
                offset: (*offset).into(),
                kind: crate::error::ParseKind::HexLiteralTooBig,
            });
        }
        // Only a stored schema text still holds a parameter here
        // (a prepared statement's are bound away before planning,
        // `session::bind_ast`); the pin reads one there as NULL.
        #[cfg(feature = "params")]
        Expr::Param(..) => RExpr::Literal(OwnedValue::Null),
        #[cfg(feature = "sql")]
        Expr::Column {
            table,
            name,
            schema,
            dquoted,
        } => {
            let db = match schema {
                None => 0,
                Some(sc) => schema_db(handle_bytes(arena, *sc)),
            };
            // An attached database's name reaches its sources (v0.16,
            // `attach`).
            #[cfg(feature = "attach")]
            let db = match schema {
                // (v0.17: any name, `main` / `temp` included: a source
                // another database handed over is reached by its own.)
                Some(sc) => {
                    let n = handle_bytes(arena, *sc);
                    core::iter::once(cur)
                        .chain(enclosing.iter())
                        .flat_map(|g| g.sources.iter())
                        .find(|s| !s.dbname.is_empty() && eq_ci(s.dbname.as_slice(), n))
                        .map_or(db, |s| s.db)
                }
                _ => db,
            };
            resolve_col_ref::<E>(*table, *name, arena, cur, enclosing, db, *dquoted)?
        }
        #[cfg(not(feature = "sql"))]
        Expr::Column { table, name } => resolve_col_ref::<E>(*table, *name, arena, cur, enclosing)?,
        #[cfg(any(feature = "triggers", feature = "foreign_keys", feature = "planner"))]
        #[cfg_attr(not(feature = "json"), allow(unused_variables))]
        Expr::TrigValue(lit, aff, coll, _, json) => {
            let v = RExpr::AffLiteral(literal_value(arena, *lit), *aff, *coll);
            #[cfg(feature = "json")]
            if *json {
                return Ok(crate::jsub::wrap(crate::json::Op::Subtyped, false, v));
            }
            v
        }
        // Row-value comparisons (resolved out of line).
        #[cfg(feature = "sql")]
        Expr::Binary(op, l, r) if is_cmp_op(*op) && (is_row(l) || is_row(r)) => {
            resolve_other::<E>(expr, arena, cur, enclosing, planner)?
        }
        Expr::Binary(op, l, r) => {
            let l = resolve_node::<E>(l, arena, cur, enclosing, &mut *planner)?;
            let e = resolve_node::<E>(r, arena, cur, enclosing, &mut *planner)?;
            binary_or_truth(*op, l, e, r)
        }
        Expr::Neg(e) => {
            let r = resolve_node::<E>(e, arena, cur, enclosing, &mut *planner);
            #[cfg(feature = "error_text")]
            if let Expr::HexTooBig(_, (text, false)) = &**e {
                note_big_hex(arena, *text, true);
            }
            RExpr::Neg(Box::new(r?))
        }
        Expr::Pos(e) => RExpr::Pos(resolve_box::<E>(e, arena, cur, enclosing, &mut *planner)?),
        Expr::Not(e) => RExpr::Not(resolve_box::<E>(e, arena, cur, enclosing, &mut *planner)?),
        Expr::IsNull(e, neg) => RExpr::IsNull(
            resolve_box::<E>(e, arena, cur, enclosing, &mut *planner)?,
            *neg,
        ),
        Expr::Cast(e, ty) => RExpr::Cast(
            resolve_box::<E>(e, arena, cur, enclosing, &mut *planner)?,
            crate::record::cast_affinity(handle_bytes(arena, *ty)),
        ),
        #[cfg(feature = "sql")]
        Expr::Collate(e, c, i) => RExpr::Collate(
            resolve_box::<E>(e, arena, cur, enclosing, &mut *planner)?,
            *c,
            *i,
        ),
        // Everything else (subqueries, row values, lists, CASE,
        // calls) is resolved out of line: this function is on the
        // stack once per level of the expression tree, so its own
        // frame is kept to the common unary / binary nodes (v0.16:
        // the deepest tree the parser admits must resolve on a
        // small stack — see `Config::max_expr_depth`).
        _ => resolve_other::<E>(expr, arena, cur, enclosing, planner)?,
    })
}

/// The database a three-part column name's schema part names
/// (v0.16, `sql`; `SourceDesc::db`): 1 for `main`, 2 for `temp`
/// (case-insensitive; the pin takes no other spelling, `temporary`
/// included), else 3, which only a CHECK constraint's or partial
/// index's table (`DB_ANY`) matches — as on the pin, which ignores
/// the schema part there. A name matching no source of its
/// database is "no such column" (`UnknownColumn`).
#[cfg(feature = "sql")]
fn schema_db(sc: &[u8]) -> u8 {
    if eq_ci(sc, b"main") {
        1
    } else if eq_ci(sc, b"temp") {
        2
    } else {
        3
    }
}

/// A column reference (out of line: see `resolve_scoped`).
#[inline(never)]
fn resolve_col_ref<E>(
    table: Option<crate::arena::ABytes>,
    name: crate::arena::ABytes,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    #[cfg(feature = "sql")] db: u8,
    #[cfg(feature = "sql")] dquoted: bool,
) -> Result<RExpr, E> {
    let r = resolve_column::<E>(
        cur,
        enclosing,
        table.map(|h| handle_bytes(arena, h)),
        handle_bytes(arena, name),
        #[cfg(feature = "sql")]
        db,
    );
    // A double-quoted name that is no column's is a string (v0.17).
    #[cfg(feature = "sql")]
    if dquoted
        && matches!(
            r,
            Err(Error::Schema {
                kind: SchemaKind::UnknownColumn
            })
        )
    {
        arena.note_string(name);
        let mut v = AVec::new();
        v.extend_from_slice(handle_bytes(arena, name));
        return Ok(RExpr::Literal(OwnedValue::Text(v)));
    }
    // The pin's message names the column as written (v0.17, #54).
    #[cfg(feature = "sql")]
    if let Err(Error::Schema {
        kind: k @ (SchemaKind::UnknownColumn | SchemaKind::AmbiguousColumn),
    }) = r
    {
        let what: &[u8] = if k == SchemaKind::UnknownColumn {
            b"no such column: "
        } else {
            b"ambiguous column name: "
        };
        let col = handle_bytes(arena, name);
        #[cfg(feature = "error_text")]
        if let Some(e) = note_col_ref(k, table, name, arena) {
            return Err(e);
        }
        return Err(match table {
            // (Placed at the reference's first part, as the pin's
            // `sqlite3RecordErrorOffsetOfExpr` walks a TK_DOT left.)
            Some(t) => {
                let tb = handle_bytes(arena, t);
                crate::error::named_at(arena, k, &[what, tb, b".", col], tb)
            }
            None => crate::error::named_at(arena, k, &[what, col], col),
        });
    }
    #[cfg(all(feature = "error_text", feature = "window"))]
    if let Err(Error::Schema {
        kind: SchemaKind::MisusedWindow,
    }) = r
    {
        return Err(crate::error::says!(
            arena,
            MisusedWindow,
            "misuse of aliased window function {}",
            crate::error::Nm(handle_bytes(arena, name))
        ));
    }
    let r = r?;
    #[cfg(feature = "sql")]
    if core::iter::once(cur)
        .chain(enclosing.iter())
        .any(|g| g.sources.iter().any(|s| s.trace.is_some()))
    {
        trace_column(cur, enclosing, table, name, arena);
    }
    Ok(r)
}

/// The bare word TRUE / FALSE: the column (or result alias) of that
/// name when one is in scope, else the integer (`Literal::Bool`).
#[inline(never)]
fn resolve_truth<E>(b: bool, cur: &ScopeGroup, enclosing: &[ScopeGroup]) -> Result<RExpr, E> {
    let name: &[u8] = if b { b"true" } else { b"false" };
    match resolve_column::<E>(
        cur,
        enclosing,
        None,
        name,
        #[cfg(feature = "sql")]
        0,
    ) {
        Err(Error::Schema {
            kind: SchemaKind::UnknownColumn,
        }) => Ok(RExpr::Literal(OwnedValue::Integer(i64::from(b)))),
        r => r,
    }
}

/// `l op r`, `r` resolved from `src`. `x IS [NOT] TRUE / FALSE`,
/// the word naming no column, is the pin's truth test (`TK_TRUTH`;
/// COLLATE and parentheses skipped): any true value IS TRUE, NULL is
/// neither. Written as the CASE it equals.
#[inline(never)]
fn binary_or_truth(op: BinOp, l: RExpr, r: RExpr, src: &Expr) -> RExpr {
    #[cfg_attr(not(feature = "sql"), allow(unused_mut))]
    let mut s = src;
    #[cfg(feature = "sql")]
    while let Expr::Collate(x, ..) = s {
        s = x;
    }
    let mut v = &r;
    while let RExpr::Collate(x, ..) = v {
        v = x;
    }
    if let (BinOp::Is | BinOp::IsNot, Expr::Literal(Literal::Bool(b))) = (op, s)
        && matches!(v, RExpr::Literal(OwnedValue::Integer(i)) if *i == i64::from(*b))
    {
        let int = |v: bool| RExpr::Literal(OwnedValue::Integer(i64::from(v)));
        let test = if *b { l } else { RExpr::Not(Box::new(l)) };
        let mut whens = AVec::new();
        whens.push((test, int(op == BinOp::Is)));
        return RExpr::Case {
            base: None,
            whens,
            otherwise: Some(Box::new(int(op == BinOp::IsNot))),
        };
    }
    RExpr::Binary(op, Box::new(l), Box::new(r))
}

/// The messages for an unresolved column that name more than the column
/// (`error_text`): its database (`main.t.x`), or that a double-quoted
/// name was perhaps meant as a string.
#[cfg(feature = "error_text")]
fn note_col_ref<E>(
    k: SchemaKind,
    table: Option<crate::arena::ABytes>,
    name: crate::arena::ABytes,
    arena: &Arena,
) -> Option<Error<E>> {
    use crate::error::{Key, Nm};
    let col = handle_bytes(arena, name);
    let what = if k == SchemaKind::UnknownColumn {
        "no such column"
    } else {
        "ambiguous column name"
    };
    let e = Error::Schema { kind: k };
    if let Some(t) = table {
        let db = arena.qualifier(t)?;
        arena.say(
            Key::Schema(k),
            Some(db),
            format_args!(
                "{what}: {}.{}.{}",
                Nm(db),
                Nm(handle_bytes(arena, t)),
                Nm(col)
            ),
        );
        return Some(e);
    }
    None
}

/// Note the pin's message for a hex literal of more than 64 bits, which
/// quotes it as written but for its `_` separators.
#[cfg(feature = "error_text")]
#[inline(never)]
fn note_big_hex(arena: &Arena, text: crate::arena::ABytes, neg: bool) {
    let text = handle_bytes(arena, text);
    let mut digits = AVec::new();
    for b in text.iter().filter(|b| **b != b'_') {
        digits.push(*b);
    }
    arena.say(
        crate::error::Key::parse(crate::error::ParseKind::HexLiteralTooBig),
        Some(text),
        format_args!(
            "hex literal too big: {}{}",
            if neg { "-" } else { "" },
            crate::error::Nm(digits.as_slice())
        ),
    );
}

/// The nodes `resolve_scoped` leaves out of its own frame.
#[inline(never)]
fn resolve_other<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    let p = planner;
    Ok(match expr {
        #[cfg(feature = "sql")]
        Expr::InSubquery(x, ..) if is_row(x) => {
            res_in_sub_row::<E>(expr, arena, cur, enclosing, p)?
        }
        Expr::InSubquery(..) => res_in_sub::<E>(expr, arena, cur, enclosing, p)?,
        Expr::ScalarSubquery(_) => res_scalar_sub::<E>(expr, arena, cur, enclosing, p)?,
        #[cfg(feature = "sql")]
        Expr::BitNot(_) => res_bit_not::<E>(expr, arena, cur, enclosing, p)?,
        // A row value anywhere but a comparison operand.
        #[cfg(feature = "sql")]
        Expr::Vector(_) => late::<E>(SchemaKind::RowValueMisused, cur, enclosing)?,
        #[cfg(feature = "sql")]
        Expr::RowItem(..) => res_row_item::<E>(expr, arena, cur, enclosing, p)?,
        #[cfg(feature = "sql")]
        Expr::Binary(op, l, r) if is_cmp_op(*op) && (is_row(l) || is_row(r)) => {
            res_row_cmp::<E>(expr, arena, cur, enclosing, p)?
        }
        #[cfg(feature = "sql")]
        Expr::Between(x, lo, hi, _) if is_row(x) || is_row(lo) || is_row(hi) => {
            res_row_between::<E>(expr, arena, cur, enclosing, p)?
        }
        #[cfg(feature = "sql")]
        Expr::InList(x, ..) if matches!(**x, Expr::Vector(_)) => {
            res_row_in_list::<E>(expr, arena, cur, enclosing, p)?
        }
        #[cfg(feature = "sql")]
        Expr::Case {
            base: Some(b),
            whens,
            ..
        } if is_row(b) || whens.iter().any(|(w, _)| is_row(w)) => {
            res_row_case::<E>(expr, arena, cur, enclosing, p)?
        }
        Expr::ExistsSubquery(_) => res_exists::<E>(expr, arena, cur, enclosing, p)?,
        Expr::InList(..) => res_in_list::<E>(expr, arena, cur, enclosing, p)?,
        Expr::Between(..) => res_between::<E>(expr, arena, cur, enclosing, p)?,
        Expr::Like(..) => res_like::<E>(expr, arena, cur, enclosing, p)?,
        Expr::Case { .. } => res_case::<E>(expr, arena, cur, enclosing, p)?,
        Expr::Func {
            name,
            distinct,
            star,
            args,
            #[cfg(feature = "sql")]
            clause,
        } => resolve_named::<E>(
            handle_bytes(arena, *name),
            *distinct,
            *star,
            args.as_slice(),
            #[cfg(feature = "sql")]
            clause.as_deref(),
            arena,
            cur,
            enclosing,
            p,
        )?,
        // `RAISE(...)` (v0.16, `triggers`): a call whose evaluation
        // fails the trigger program (`eval_lazy`).
        #[cfg(feature = "triggers")]
        Expr::Raise(kind, msg, in_trigger) => {
            if !*in_trigger {
                return late::<E>(SchemaKind::RaiseOutsideTrigger, cur, enclosing);
            }
            let mut args = AVec::new();
            if let Some(m) = msg {
                args.push(resolve_node::<E>(m, arena, cur, enclosing, p)?);
            }
            RExpr::Scalar(ScalarFn::Raise(*kind), args)
        }
        // Handled by `resolve_scoped` itself.
        _ => return Err(Error::Unsupported),
    })
}

/// `resolve_other`'s `in_sub_row` node (out of line, v0.16: see
/// `resolve_scoped`).
#[cfg(feature = "sql")]
#[inline(never)]
fn res_in_sub_row<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    #[allow(unreachable_patterns)]
    Ok(match expr {
        Expr::InSubquery(x, stmt, neg) if is_row(x) => {
            let xp = resolve_row::<E>(x, arena, cur, enclosing, &mut *planner)?;
            let plan = planner(stmt, cur, enclosing)?;
            if plan.width() != xp.len() {
                sub_width::<E>(arena, plan.width(), xp.len());
                return late::<E>(SchemaKind::ColumnCountMismatch, cur, enclosing);
            }
            RExpr::InSub(
                Box::new(RExpr::Scalar(ScalarFn::Vector, xp)),
                Box::new(plan),
                *neg,
            )
        }
        _ => return Err(Error::Unsupported),
    })
}

/// `resolve_other`'s `in_sub` node (out of line, v0.16: see
/// `resolve_scoped`).
#[inline(never)]
fn res_in_sub<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    #[allow(unreachable_patterns)]
    Ok(match expr {
        Expr::InSubquery(x, stmt, neg) => {
            let xr = resolve_node::<E>(x, arena, cur, enclosing, &mut *planner)?;
            let plan = planner(stmt, cur, enclosing)?;
            if plan.width() != 1 {
                sub_width::<E>(arena, plan.width(), 1);
                return late::<E>(SchemaKind::ColumnCountMismatch, cur, enclosing);
            }
            RExpr::InSub(Box::new(xr), Box::new(plan), *neg)
        }
        _ => return Err(Error::Unsupported),
    })
}

/// `resolve_other`'s `scalar_sub` node (out of line, v0.16: see
/// `resolve_scoped`).
#[inline(never)]
fn res_scalar_sub<E>(
    expr: &Expr,
    #[cfg_attr(not(feature = "error_text"), allow(unused_variables))] arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    #[allow(unreachable_patterns)]
    Ok(match expr {
        Expr::ScalarSubquery(stmt) => {
            let plan = planner(stmt, cur, enclosing)?;
            if plan.width() != 1 {
                sub_width::<E>(arena, plan.width(), 1);
                return late::<E>(SchemaKind::ColumnCountMismatch, cur, enclosing);
            }
            RExpr::SubScalar(Box::new(first_row_limit(plan)))
        }
        _ => return Err(Error::Unsupported),
    })
}

/// `resolve_other`'s `bit_not` node (out of line, v0.16: see
/// `resolve_scoped`).
#[cfg(feature = "sql")]
#[inline(never)]
fn res_bit_not<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    #[allow(unreachable_patterns)]
    Ok(match expr {
        Expr::BitNot(e) => {
            let mut args = AVec::new();
            args.push(resolve_node::<E>(e, arena, cur, enclosing, &mut *planner)?);
            RExpr::Scalar(ScalarFn::BitNot, args)
        }
        _ => return Err(Error::Unsupported),
    })
}

/// `resolve_other`'s `row_item` node (out of line, v0.16: see
/// `resolve_scoped`).
#[cfg(feature = "sql")]
#[inline(never)]
fn res_row_item<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    #[allow(unreachable_patterns)]
    Ok(match expr {
        Expr::RowItem(e, i, n) => {
            let parts = resolve_row::<E>(e, arena, cur, enclosing, &mut *planner)?;
            if parts.len() != usize::from(*n) {
                return Err(match **e {
                    // (`SET a = (SELECT 1, 2)` is a scalar subquery.)
                    Expr::ScalarSubquery(_) if *n == 1 => crate::error::says!(
                        arena,
                        ColumnCountMismatch,
                        "sub-select returns {} columns - expected 1",
                        parts.len()
                    ),
                    _ => crate::error::says!(
                        arena,
                        ColumnCountMismatch,
                        "{n} columns assigned {} values",
                        parts.len()
                    ),
                });
            }
            parts
                .as_slice()
                .get(usize::from(*i))
                .cloned()
                .ok_or(Error::Schema {
                    kind: SchemaKind::ColumnCountMismatch,
                })?
        }
        _ => return Err(Error::Unsupported),
    })
}

/// `resolve_other`'s `row_cmp` node (out of line, v0.16: see
/// `resolve_scoped`).
#[cfg(feature = "sql")]
#[inline(never)]
fn res_row_cmp<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    #[allow(unreachable_patterns)]
    Ok(match expr {
        Expr::Binary(op, l, r) if is_cmp_op(*op) && (is_row(l) || is_row(r)) => {
            let lp = resolve_row::<E>(l, arena, cur, enclosing, &mut *planner)?;
            let rp = resolve_row::<E>(r, arena, cur, enclosing, &mut *planner)?;
            row_cmp::<E>(*op, lp.as_slice(), rp.as_slice())?
        }
        _ => return Err(Error::Unsupported),
    })
}

/// `resolve_other`'s `row_between` node (out of line, v0.16: see
/// `resolve_scoped`).
#[cfg(feature = "sql")]
#[inline(never)]
fn res_row_between<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    #[allow(unreachable_patterns)]
    Ok(match expr {
        Expr::Between(x, lo, hi, neg) if is_row(x) || is_row(lo) || is_row(hi) => {
            let xp = resolve_row::<E>(x, arena, cur, enclosing, &mut *planner)?;
            let lp = resolve_row::<E>(lo, arena, cur, enclosing, &mut *planner)?;
            let hp = resolve_row::<E>(hi, arena, cur, enclosing, &mut *planner)?;
            let b = RExpr::Binary(
                BinOp::And,
                Box::new(row_cmp::<E>(BinOp::Ge, xp.as_slice(), lp.as_slice())?),
                Box::new(row_cmp::<E>(BinOp::Le, xp.as_slice(), hp.as_slice())?),
            );
            if *neg { RExpr::Not(Box::new(b)) } else { b }
        }
        _ => return Err(Error::Unsupported),
    })
}

/// `resolve_other`'s `row_in_list` node (out of line, v0.16: see
/// `resolve_scoped`).
#[cfg(feature = "sql")]
#[inline(never)]
fn res_row_in_list<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    #[allow(unreachable_patterns)]
    Ok(match expr {
        Expr::InList(x, list, neg) if matches!(**x, Expr::Vector(_)) => {
            let xp = resolve_row::<E>(x, arena, cur, enclosing, &mut *planner)?;
            let mut items = AVec::new();
            for e in list.iter() {
                // Each item must itself be a row value of the
                // same size (the pin's VALUES rewrite: "IN(...)
                // element has N terms - expected M").
                let width = |got: usize| {
                    crate::error::says!(@key Schema(SchemaKind::RowValueMisused), row_misused();
                        arena,
                        "IN(...) element has {got} term{} - expected {}",
                        if got > 1 { "s" } else { "" },
                        xp.len())
                };
                let Expr::Vector(_) = e else {
                    return Err(width(1));
                };
                let ip = resolve_row::<E>(e, arena, cur, enclosing, &mut *planner)?;
                if ip.len() != xp.len() {
                    return Err(width(ip.len()));
                }
                items.push(RExpr::Scalar(ScalarFn::Vector, ip));
            }
            RExpr::InList(
                Box::new(RExpr::Scalar(ScalarFn::Vector, xp)),
                items.into(),
                *neg,
                false,
            )
        }
        _ => return Err(Error::Unsupported),
    })
}

/// `resolve_other`'s `row_case` node (out of line, v0.16: see
/// `resolve_scoped`).
#[cfg(feature = "sql")]
#[inline(never)]
fn res_row_case<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    #[allow(unreachable_patterns)]
    Ok(match expr {
        Expr::Case {
            base: Some(b),
            whens,
            otherwise,
        } if is_row(b) || whens.iter().any(|(w, _)| is_row(w)) => {
            // `CASE (a, b) WHEN (x, y) ...` compares like `=`:
            // the searched CASE of the row comparisons.
            let bp = resolve_row::<E>(b, arena, cur, enclosing, &mut *planner)?;
            let mut ws = AVec::new();
            for (w, t) in whens.iter() {
                let wp = resolve_row::<E>(w, arena, cur, enclosing, &mut *planner)?;
                ws.push((
                    row_cmp::<E>(BinOp::Eq, bp.as_slice(), wp.as_slice())?,
                    resolve_node::<E>(t, arena, cur, enclosing, &mut *planner)?,
                ));
            }
            RExpr::Case {
                base: None,
                whens: ws,
                otherwise: match otherwise {
                    Some(o) => Some(resolve_box::<E>(o, arena, cur, enclosing, &mut *planner)?),
                    None => None,
                },
            }
        }
        _ => return Err(Error::Unsupported),
    })
}

/// `resolve_other`'s `exists` node (out of line, v0.16: see
/// `resolve_scoped`).
#[inline(never)]
fn res_exists<E>(
    expr: &Expr,
    _arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    #[allow(unreachable_patterns)]
    Ok(match expr {
        Expr::ExistsSubquery(stmt) => {
            let mut plan = planner(stmt, cur, enclosing)?;
            mark_exists_inert(&mut plan);
            RExpr::SubExists(Box::new(first_row_limit(plan)))
        }
        _ => return Err(Error::Unsupported),
    })
}

/// `resolve_other`'s `in_list` node (out of line, v0.16: see
/// `resolve_scoped`).
#[inline(never)]
fn res_in_list<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    #[allow(unreachable_patterns)]
    Ok(match expr {
        Expr::InList(x, list, neg) => {
            let mut out = AVec::new();
            for e in list.iter() {
                out.push(resolve_node::<E>(e, arena, cur, enclosing, &mut *planner)?);
            }
            RExpr::InList(
                resolve_box::<E>(x, arena, cur, enclosing, &mut *planner)?,
                out.into(),
                *neg,
                false,
            )
        }
        _ => return Err(Error::Unsupported),
    })
}

/// `resolve_other`'s `between` node (out of line, v0.16: see
/// `resolve_scoped`).
#[inline(never)]
fn res_between<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    #[allow(unreachable_patterns)]
    Ok(match expr {
        Expr::Between(x, lo, hi, neg) => RExpr::Between(
            resolve_box::<E>(x, arena, cur, enclosing, &mut *planner)?,
            resolve_box::<E>(lo, arena, cur, enclosing, &mut *planner)?,
            resolve_box::<E>(hi, arena, cur, enclosing, &mut *planner)?,
            *neg,
        ),
        _ => return Err(Error::Unsupported),
    })
}

/// `resolve_other`'s `like` node (out of line, v0.16: see
/// `resolve_scoped`).
#[inline(never)]
fn res_like<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    #[allow(unreachable_patterns)]
    Ok(match expr {
        Expr::Like(x, p, neg) => RExpr::Like(
            resolve_box::<E>(x, arena, cur, enclosing, &mut *planner)?,
            resolve_box::<E>(p, arena, cur, enclosing, &mut *planner)?,
            *neg,
        ),
        _ => return Err(Error::Unsupported),
    })
}

/// `resolve_other`'s `case` node (out of line, v0.16: see
/// `resolve_scoped`).
#[inline(never)]
fn res_case<E>(
    expr: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    #[allow(unreachable_patterns)]
    Ok(match expr {
        Expr::Case {
            base,
            whens,
            otherwise,
        } => {
            let mut ws = AVec::new();
            for (w, t) in whens.iter() {
                ws.push((
                    resolve_node::<E>(w, arena, cur, enclosing, &mut *planner)?,
                    resolve_node::<E>(t, arena, cur, enclosing, &mut *planner)?,
                ));
            }
            RExpr::Case {
                base: match base {
                    Some(b) => Some(resolve_box::<E>(b, arena, cur, enclosing, &mut *planner)?),
                    None => None,
                },
                whens: ws,
                otherwise: match otherwise {
                    Some(o) => Some(resolve_box::<E>(o, arena, cur, enclosing, &mut *planner)?),
                    None => None,
                },
            }
        }
        _ => return Err(Error::Unsupported),
    })
}

/// An error the pin raises only when it codes the expression
/// (v0.17 review fix): a row value out of place, RAISE outside a
/// trigger, a subquery of the wrong width. While a SELECT core
/// resolves an ORDER BY the pin never codes (`ScopeGroup::late`, on
/// it or an enclosing group), the first such error waits there and
/// the expression stands as NULL; elsewhere it fails now.
#[cfg(feature = "sql")]
pub(crate) fn late<E>(
    kind: SchemaKind,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
) -> Result<RExpr, E> {
    let Some(g) = core::iter::once(cur)
        .chain(enclosing)
        .find(|g| g.late.get().is_some())
    else {
        return Err(Error::Schema { kind });
    };
    if g.late.get() == Some(None) {
        g.late.set(Some(Some(kind)));
    }
    Ok(RExpr::Literal(OwnedValue::Null))
}

/// A FROM subquery's (or CTE's, view's, CREATE TABLE AS's) columns
/// look their collations up as the pin takes their types
/// (`sqlite3SubqueryColumnTypes`, at prepare, v0.17): its leftmost
/// core's items, an unknown one failing at once.
#[cfg(feature = "sql")]
pub(crate) fn lead_colls<E>(p: &SubPlan) -> Result<(), E> {
    let lead = match p.values.as_slice().first() {
        Some(r) if p.items.is_empty() => r.as_slice(),
        _ => p.items.as_slice(),
    };
    lead_row::<E>(lead)
}

/// `lead_colls` over one row of items.
#[cfg(feature = "sql")]
pub(crate) fn lead_row<E>(lead: &[RExpr]) -> Result<(), E> {
    if lead.iter().any(|e| expr_coll(e).is_some_and(Coll::refused)) {
        return Err(Error::Schema {
            kind: SchemaKind::UnknownCollation,
        });
    }
    Ok(())
}

/// The columns `e` reads look their collations up (v0.17): the pin
/// takes the types of a subquery that lists them.
#[cfg(all(feature = "functions", feature = "window"))]
pub(crate) fn column_colls<E>(e: &RExpr) -> Result<(), E> {
    if matches!(e, RExpr::Column(..)) {
        return lead_row::<E>(core::slice::from_ref(e));
    }
    let mut r = Ok(());
    each_child(e, &mut |c| {
        if r.is_ok() {
            r = column_colls::<E>(c);
        }
    });
    r
}

/// A WHERE or ON term that compares with a column on its right looks
/// that column's collation up too (v0.17): the pin's planner also takes
/// it the other way round (`exprCommute`), to find an index.
#[cfg(all(feature = "functions", feature = "expr_index"))]
pub(crate) fn commuted_colls<E>(e: &RExpr) -> Result<(), E> {
    match e {
        RExpr::Binary(BinOp::And | BinOp::Or, a, b) => {
            commuted_colls::<E>(a)?;
            commuted_colls::<E>(b)
        }
        RExpr::Binary(op, _, r)
            if is_cmp_op(*op)
                && !matches!(op, BinOp::Ne | BinOp::IsNot)
                && matches!(&**r, RExpr::Column(..)) =>
        {
            lead_row::<E>(core::slice::from_ref(&**r))
        }
        _ => Ok(()),
    }
}

/// A sort or comparison key's collation (v0.17, `sql`): the pin
/// builds an ORDER BY's, GROUP BY's, DISTINCT's or compound's key
/// whenever it codes the SELECT, so an unknown collation there fails
/// (even where the ORDER BY is then dropped), unless the SELECT sits
/// in an enclosing term the pin never codes (`late`, on an enclosing
/// group only).
#[cfg(feature = "sql")]
pub(crate) fn key_coll<E>(c: Coll, enclosing: &[ScopeGroup]) -> Result<(), E> {
    if !c.refused() {
        return Ok(());
    }
    let kind = SchemaKind::UnknownCollation;
    let Some(g) = enclosing.iter().find(|g| g.late.get().is_some()) else {
        return Err(Error::Schema { kind });
    };
    if g.late.get() == Some(None) {
        g.late.set(Some(Some(kind)));
    }
    Ok(())
}

/// `late` without the `sql` feature: the error, now.
#[cfg(not(feature = "sql"))]
fn late<E>(kind: SchemaKind, _: &ScopeGroup, _: &[ScopeGroup]) -> Result<RExpr, E> {
    Err(Error::Schema { kind })
}

/// Note the message of a subquery of `n` columns where `want` belong.
#[inline(always)]
#[cfg_attr(not(feature = "error_text"), allow(unused_variables))]
fn sub_width<E>(arena: &Arena, n: usize, want: usize) {
    #[cfg(feature = "error_text")]
    let _: Error<E> = crate::error::says!(
        arena,
        ColumnCountMismatch,
        "sub-select returns {n} columns - expected {want}"
    );
}

/// The pin's "row value misused" (v0.16).
#[cfg(feature = "sql")]
fn row_misused<E>() -> Error<E> {
    Error::Schema {
        kind: SchemaKind::RowValueMisused,
    }
}

/// `=`, `<>`, `<`, `<=`, `>`, `>=`, `IS`, `IS NOT`: the operators
/// that compare row values (v0.16).
#[cfg(feature = "sql")]
fn is_cmp_op(op: BinOp) -> bool {
    matches!(
        op,
        BinOp::Eq
            | BinOp::Ne
            | BinOp::Lt
            | BinOp::Le
            | BinOp::Gt
            | BinOp::Ge
            | BinOp::Is
            | BinOp::IsNot
    )
}

/// Whether `e` may be a row value (v0.16): a written `(a, b,
/// ...)` or a scalar subquery (whose width only planning
/// tells).
#[cfg(feature = "sql")]
fn is_row(e: &Expr) -> bool {
    matches!(e, Expr::Vector(_) | Expr::ScalarSubquery(_))
}

/// Resolve an operand that may be a row value (v0.16): its
/// elements — one for a scalar. A written row value's elements
/// must be scalars; a scalar subquery of n > 1 columns gives n
/// copies of its plan, part `i` yielding column `i` of the
/// first row.
#[cfg(feature = "sql")]
fn resolve_row<E>(
    e: &Expr,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<AVec<RExpr>, E> {
    let mut out = AVec::new();
    match e {
        Expr::Vector(items) => {
            for x in items.iter() {
                out.push(resolve_node::<E>(x, arena, cur, enclosing, &mut *planner)?);
            }
        }
        Expr::ScalarSubquery(stmt) => {
            let plan = first_row_limit(planner(stmt, cur, enclosing)?);
            for i in 0..plan.width() {
                let mut p = plan.clone();
                p.scalar_col = i;
                out.push(RExpr::SubScalar(Box::new(p)));
            }
        }
        _ => out.push(resolve_node::<E>(e, arena, cur, enclosing, &mut *planner)?),
    }
    Ok(out)
}

/// A comparison of two resolved operands as the pin's vector
/// comparison (v0.16, `codeVectorCompare`), written with scalar
/// operators so affinity and collation stay per element: `=` /
/// `IS` are the AND of the element tests, `<>` / `IS NOT` their
/// OR, and `<` (`<=`, `>`, `>=`) is lexicographic — `a1 < b1 OR
/// (a1 = b1 AND (rest))`, the last element taking the operator
/// itself. Three-valued logic gives the pin's NULL answers. Two
/// scalars compare directly; operands of different sizes are
/// "row value misused".
#[cfg(feature = "sql")]
fn row_cmp<E>(op: BinOp, l: &[RExpr], r: &[RExpr]) -> Result<RExpr, E> {
    if l.len() != r.len() {
        return Err(row_misused());
    }
    let bin = |op: BinOp, a: RExpr, b: RExpr| RExpr::Binary(op, Box::new(a), Box::new(b));
    let pair = |i: usize, op: BinOp| match (l.get(i), r.get(i)) {
        (Some(a), Some(b)) => Ok(bin(op, a.clone(), b.clone())),
        _ => Err(row_misused()),
    };
    let n = l.len();
    let Some(last) = n.checked_sub(1) else {
        return Err(row_misused());
    };
    let (join, elem) = match op {
        BinOp::Eq | BinOp::Is => (BinOp::And, op),
        BinOp::Ne => (BinOp::Or, BinOp::Ne),
        BinOp::IsNot => (BinOp::Or, BinOp::IsNot),
        _ => {
            let strict = if matches!(op, BinOp::Lt | BinOp::Le) {
                BinOp::Lt
            } else {
                BinOp::Gt
            };
            let mut acc = pair(last, op)?;
            for i in (0..last).rev() {
                acc = bin(
                    BinOp::Or,
                    pair(i, strict)?,
                    bin(BinOp::And, pair(i, BinOp::Eq)?, acc),
                );
            }
            // (v0.17, `planner`: under a double NOT, which changes
            // no value, so the planner does not take the pin's vector
            // comparison for an OR of branches it could read through
            // a MULTI-INDEX OR.)
            #[cfg(feature = "planner")]
            if last > 0 {
                acc = RExpr::Not(Box::new(RExpr::Not(Box::new(acc))));
            }
            return Ok(acc);
        }
    };
    let mut acc = pair(0, elem)?;
    for i in 1..n {
        acc = bin(join, acc, pair(i, elem)?);
    }
    Ok(acc)
}

fn resolve_args<E>(
    args: &[Expr],
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<AVec<RExpr>, E> {
    let mut out = AVec::new();
    for a in args.iter() {
        out.push(resolve_node::<E>(a, arena, cur, enclosing, &mut *planner)?);
    }
    Ok(out)
}

/// Whether this build defines an SQL function of the name (v0.17,
/// `pragma_lists`: `PRAGMA function_list` keeps the pin's rows of
/// those only): a scalar, aggregate or window function, or (with
/// `json`) the `->` / `->>` operators, which the pin lists as
/// functions.
#[cfg(any(feature = "pragma_lists", feature = "functions"))]
pub(crate) fn builtin_known(name: &[u8]) -> bool {
    #[cfg(feature = "window")]
    if crate::window::WinFn::builtin(name).is_some() {
        return true;
    }
    #[cfg(feature = "json")]
    if name == b"->" || name == b"->>" {
        return true;
    }
    scalar_fn(name).is_some() || agg_kind(name).is_some()
}

/// The scalar function a name calls (case-insensitive), or None
/// for a name the pin does not define (or this build leaves out).
/// Whether `name` is a scalar function (v0.16, `window`: OVER on
/// one is the pin's "may not be used as a window function").
#[cfg(feature = "window")]
pub(crate) fn is_scalar_name(name: &[u8]) -> bool {
    scalar_fn(name).is_some()
}

fn scalar_fn(name: &[u8]) -> Option<ScalarFn> {
    const BASE: &[(&[u8], ScalarFn)] = &[
        (b"abs", ScalarFn::Abs),
        (b"length", ScalarFn::Length),
        (b"upper", ScalarFn::Upper),
        (b"lower", ScalarFn::Lower),
        (b"coalesce", ScalarFn::Coalesce),
        (b"ifnull", ScalarFn::Coalesce),
        (b"nullif", ScalarFn::Nullif),
        (b"typeof", ScalarFn::Typeof),
        (b"substr", ScalarFn::Substr),
        (b"substring", ScalarFn::Substr),
        (b"round", ScalarFn::Round),
        (b"hex", ScalarFn::Hex),
        (b"trim", ScalarFn::Trim),
        (b"ltrim", ScalarFn::Ltrim),
        (b"rtrim", ScalarFn::Rtrim),
        (b"replace", ScalarFn::Replace),
        (b"instr", ScalarFn::Instr),
        (b"sign", ScalarFn::Sign),
        (b"iif", ScalarFn::Iif),
    ];
    #[cfg(feature = "sql")]
    const V16: &[(&[u8], ScalarFn)] = &[
        (b"if", ScalarFn::Iif),
        (b"like", ScalarFn::Like),
        (b"glob", ScalarFn::Glob),
        (b"printf", ScalarFn::Printf),
        (b"format", ScalarFn::Printf),
        (b"quote", ScalarFn::Quote),
        (b"char", ScalarFn::Char),
        (b"unicode", ScalarFn::Unicode),
        (b"zeroblob", ScalarFn::Zeroblob),
        (b"randomblob", ScalarFn::Randomblob),
        (b"random", ScalarFn::Random),
        (b"last_insert_rowid", ScalarFn::LastInsertRowid),
        (b"changes", ScalarFn::Changes),
        (b"total_changes", ScalarFn::TotalChanges),
        (b"likely", ScalarFn::Likely),
        (b"unlikely", ScalarFn::Likely),
        (b"likelihood", ScalarFn::Likely),
        (b"concat", ScalarFn::Concat),
        (b"concat_ws", ScalarFn::ConcatWs),
        (b"octet_length", ScalarFn::OctetLength),
        (b"unhex", ScalarFn::Unhex),
        (b"sqlite_version", ScalarFn::SqliteVersion),
        (b"sqlite_source_id", ScalarFn::SqliteSourceId),
        (b"sqlite_compileoption_used", ScalarFn::CompileoptionUsed),
        (b"sqlite_compileoption_get", ScalarFn::CompileoptionGet),
        (b"unistr", ScalarFn::Unistr),
        (b"unistr_quote", ScalarFn::UnistrQuote),
    ];
    #[cfg(not(feature = "sql"))]
    const V16: &[(&[u8], ScalarFn)] = &[];
    let f = BASE
        .iter()
        .chain(V16.iter())
        .find(|(n, _)| eq_ci(name, n))
        .map(|(_, f)| *f);
    #[cfg(feature = "json")]
    if f.is_none()
        && let Some(j) = crate::json::JsonFn::lookup(name)
    {
        return Some(ScalarFn::Json(j));
    }
    #[cfg(feature = "datetime")]
    if f.is_none()
        && let Some(d) = crate::datetime::DateFn::lookup(name)
    {
        return Some(ScalarFn::Date(d));
    }
    #[cfg(feature = "fts5")]
    if f.is_none() {
        if eq_ci(name, b"match") {
            return Some(ScalarFn::Match);
        }
        if let Some(a) = crate::fts5::aux::AuxFn::lookup(name) {
            return Some(ScalarFn::Fts5(a));
        }
        #[cfg(feature = "fts5_options")]
        for (n, f) in [
            (&b"fts5_locale"[..], ScalarFn::Fts5Locale),
            (b"fts5_insttoken", ScalarFn::Fts5Insttoken),
            (b"fts5_source_id", ScalarFn::Fts5SourceId),
        ] {
            if eq_ci(name, n) {
                return Some(f);
            }
        }
        #[cfg(feature = "fts4")]
        {
            if eq_ci(name, b"fts3_tokenizer") {
                return Some(ScalarFn::Fts3Tokenizer);
            }
            if let Some(a) = crate::fts3::aux::AuxFn::lookup(name) {
                return Some(ScalarFn::Fts3(a));
            }
        }
    }
    #[cfg(feature = "rtree")]
    if f.is_none() {
        if eq_ci(name, b"rtreenode") {
            return Some(ScalarFn::RtreeNode);
        }
        if eq_ci(name, b"rtreedepth") {
            return Some(ScalarFn::RtreeDepth);
        }
    }
    #[cfg(feature = "math")]
    if f.is_none() {
        return crate::math::MathFn::lookup(name).map(ScalarFn::Math);
    }
    f
}

/// The argument counts a scalar function takes, as on the pin.
fn arity(f: ScalarFn) -> (usize, usize) {
    match f {
        // The pin's coalesce() takes two or more arguments (the
        // name-dependent `ifnull` form is exactly two; see
        // `resolve_func`). v0.16 review fix, ungated: one argument
        // used to run.
        ScalarFn::Coalesce => (2, usize::MAX),
        ScalarFn::Nullif | ScalarFn::Instr => (2, 2),
        #[cfg(feature = "rtree")]
        ScalarFn::RtreeNode => (2, 2),
        #[cfg(feature = "fts5")]
        ScalarFn::Match => (2, 2),
        #[cfg(feature = "fts5")]
        ScalarFn::Fts5(_) => (1, usize::MAX),
        #[cfg(feature = "fts5_options")]
        ScalarFn::Fts5Locale => (2, 2),
        #[cfg(feature = "fts5_options")]
        ScalarFn::Fts5Insttoken => (1, 1),
        #[cfg(feature = "fts5_options")]
        ScalarFn::Fts5SourceId => (0, 0),
        #[cfg(feature = "fts4")]
        ScalarFn::Fts3(a) => match a {
            crate::fts3::aux::AuxFn::Snippet => (1, usize::MAX),
            crate::fts3::aux::AuxFn::Matchinfo => (1, 2),
            _ => (1, 1),
        },
        #[cfg(feature = "fts4")]
        ScalarFn::Fts3Tokenizer => (1, 2),
        ScalarFn::Substr => (2, 3),
        ScalarFn::Round | ScalarFn::Trim | ScalarFn::Ltrim | ScalarFn::Rtrim => (1, 2),
        ScalarFn::Replace => (3, 3),
        // The pin's iif() is a CASE of (condition, value) pairs
        // with an optional ELSE (3.48+): two or more arguments.
        #[cfg(feature = "sql")]
        ScalarFn::Iif => (2, usize::MAX),
        #[cfg(not(feature = "sql"))]
        ScalarFn::Iif => (3, 3),
        #[cfg(feature = "sql")]
        ScalarFn::Like => (2, 3),
        #[cfg(feature = "sql")]
        ScalarFn::Glob => (2, 2),
        ScalarFn::MinN | ScalarFn::MaxN => (2, usize::MAX),
        #[cfg(feature = "sql")]
        ScalarFn::Printf | ScalarFn::Char => (0, usize::MAX),
        #[cfg(feature = "sql")]
        ScalarFn::Random
        | ScalarFn::LastInsertRowid
        | ScalarFn::Changes
        | ScalarFn::TotalChanges
        | ScalarFn::SqliteVersion
        | ScalarFn::SqliteSourceId => (0, 0),
        #[cfg(feature = "sql")]
        ScalarFn::Likely | ScalarFn::Unhex => (1, 2),
        #[cfg(feature = "sql")]
        ScalarFn::Concat => (1, usize::MAX),
        #[cfg(feature = "sql")]
        ScalarFn::ConcatWs => (2, usize::MAX),
        #[cfg(feature = "math")]
        ScalarFn::Math(m) => m.arity(),
        #[cfg(feature = "json")]
        ScalarFn::Json(j) => j.arity(),
        #[cfg(feature = "datetime")]
        ScalarFn::Date(d) => d.arity(),
        _ => (1, 1),
    }
}

/// Without `window` a call resolves as `resolve_call_body` does.
#[cfg(not(feature = "window"))]
use resolve_call_body as resolve_func;

/// Without `functions` every call is a built-in function's.
#[cfg(not(feature = "functions"))]
use resolve_func as resolve_named;

/// The registered function a call of `name` with `n` arguments runs
/// (`functions`), or the pin's refusal: "wrong number of arguments"
/// when functions of the name take other counts (a removed one still
/// hides the built-in function it took the place of), and "unsafe use
/// of" when the file's schema calls a `DIRECT_ONLY` one.
#[cfg(feature = "functions")]
pub(crate) fn user_fn<E>(
    arena: &Arena,
    name: &[u8],
    n: usize,
) -> Result<Option<(crate::function::UserFn, crate::function::Shape)>, E> {
    use crate::function::{Found, FunctionFlags};
    let Some(notes) = arena.functions() else {
        return Ok(None);
    };
    let known = || builtin_known(name);
    let kind = match notes.functions.find(name, n) {
        Found::Fn(f, shape) => {
            let direct = f.flags().contains(FunctionFlags::DIRECT_ONLY);
            // `PRAGMA trusted_schema` off (`session::trust`).
            #[cfg(feature = "pragma_settings")]
            let direct =
                direct || (notes.untrusted.get() && !f.flags().contains(FunctionFlags::INNOCUOUS));
            if direct && notes.in_schema(name) {
                return Err(crate::error::named(
                    arena,
                    SchemaKind::UnsafeFunction,
                    &[b"unsafe use of ", name, b"()"],
                ));
            }
            return Ok(Some((f, shape)));
        }
        Found::No if known() || !notes.functions.named(name) => return Ok(None),
        Found::Removed
            if (!known() || crate::function::overloaded(name, n))
                && !notes.functions.named(name) =>
        {
            SchemaKind::UnknownFunction
        }
        Found::No | Found::Removed => SchemaKind::WrongArgumentCount,
    };
    Err(if kind == SchemaKind::UnknownFunction {
        crate::error::named_at(arena, kind, &[b"no such function: ", name], name)
    } else {
        crate::error::named_at(
            arena,
            kind,
            &[b"wrong number of arguments to function ", name, b"()"],
            name,
        )
    })
}

/// Whether a call of `name` is a full-text table's auxiliary function,
/// whatever the application registered (the pin's xFindFunction): its
/// first argument is a column of such a table.
#[cfg(all(feature = "functions", feature = "fts5"))]
fn aux_call<E>(
    name: &[u8],
    args: &[Expr],
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> bool {
    let five = crate::fts5::aux::AuxFn::lookup(name).is_some();
    #[cfg(feature = "fts4")]
    let three = crate::fts3::aux::AuxFn::lookup(name).is_some();
    #[cfg(not(feature = "fts4"))]
    let three = false;
    if !(five || three) || !arena.functions().is_some_and(|n| n.functions.named(name)) {
        return false;
    }
    let Some(Ok(RExpr::Column(slot, ..))) = args
        .first()
        .map(|a| resolve_node::<E>(a, arena, cur, enclosing, planner))
    else {
        return false;
    };
    core::iter::once(cur).chain(enclosing.iter()).any(|g| {
        g.sources.iter().zip(g.offsets.iter()).any(|(s, off)| {
            #[cfg(feature = "fts4")]
            let has = if s.fts3 { three } else { five };
            #[cfg(not(feature = "fts4"))]
            let has = five;
            has && s.fts_col.is_some()
                && slot.checked_sub(*off).is_some_and(|c| c < s.columns.len())
        })
    })
}

/// A function call (`functions`): the application's function of the
/// name and argument count, else the built-in one.
#[cfg(feature = "functions")]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn resolve_named<E>(
    name: &[u8],
    distinct: bool,
    star: bool,
    args: &[Expr],
    clause: Option<&crate::sql::ast::FuncClause>,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    use crate::function::Shape;
    #[cfg(feature = "window")]
    let over = clause.is_some_and(|c| c.over.is_some());
    #[cfg(not(feature = "window"))]
    let over = false;
    #[cfg(feature = "fts5")]
    let over = over || aux_call::<E>(name, args, arena, cur, enclosing, planner);
    if !over && let Some((f, shape)) = user_fn::<E>(arena, name, args.len())? {
        if shape == Shape::Scalar {
            if let Some(c) = clause {
                let (kind, what): (_, &[u8]) = if c.order_by.is_empty() {
                    (SchemaKind::FilterNonAggregate, b"FILTER")
                } else {
                    (SchemaKind::OrderByNonAggregate, b"ORDER BY")
                };
                return Err(crate::error::named_at(
                    arena,
                    kind,
                    &[what, b" may not be used with non-aggregate ", name, b"()"],
                    name,
                ));
            }
            // (`f(*)` is `f()`, and DISTINCT is ignored.)
            #[cfg_attr(not(feature = "json"), allow(unused_mut))]
            let mut args = resolve_args::<E>(args, arena, cur, enclosing, planner)?;
            #[cfg(feature = "json")]
            for x in args.as_mut_slice() {
                crate::jsub::carry(x);
            }
            return Ok(RExpr::Scalar(ScalarFn::User(f), args));
        }
        #[cfg(feature = "window")]
        let was = cur.win.ok.replace(false);
        let r = resolve_agg::<E>(
            AggKind::User(f),
            name,
            distinct,
            star,
            args,
            clause,
            arena,
            cur,
            enclosing,
            planner,
        );
        #[cfg(feature = "window")]
        cur.win.ok.set(was);
        return r;
    }
    resolve_func::<E>(
        name, distinct, star, args, clause, arena, cur, enclosing, planner,
    )
}

/// A function call (v0.16, `window`: a call with OVER is a window
/// call, a built-in window function without one the pin's misuse,
/// and no window call may sit inside an aggregate's arguments,
/// ORDER BY or FILTER).
#[cfg(feature = "window")]
#[allow(clippy::too_many_arguments)]
fn resolve_func<E>(
    name: &[u8],
    distinct: bool,
    star: bool,
    args: &[Expr],
    clause: Option<&crate::sql::ast::FuncClause>,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    {
        if let Some(c) = clause
            && let Some(over) = &c.over
        {
            return crate::window::resolve_call::<E>(
                name, distinct, star, args, c, over, arena, cur, enclosing, planner,
            );
        }
        if crate::window::WinFn::builtin(name).is_some() {
            return Err(crate::error::says!(
                @at name;
                arena,
                MisusedWindow,
                "misuse of window function {}()",
                crate::error::Nm(name)
            ));
        }
        let aggregate = agg_kind(name)
            .is_some_and(|k| !(matches!(k, AggKind::Min | AggKind::Max) && args.len() > 1));
        if aggregate {
            let was = cur.win.ok.replace(false);
            let r = resolve_call_body::<E>(
                name, distinct, star, args, clause, arena, cur, enclosing, planner,
            );
            cur.win.ok.set(was);
            return r;
        }
    }
    resolve_call_body::<E>(
        name, distinct, star, args, clause, arena, cur, enclosing, planner,
    )
}

/// What `e` misuses: an aggregate or an alias of one inside an
/// aggregate's arguments, else (`outer`) the first aggregate, or alias
/// of one, that belongs to no aggregate. Each is a name of the
/// statement text.
#[cfg(feature = "error_text")]
enum Misuse {
    Nested(crate::arena::ABytes),
    Aliased(crate::arena::ABytes),
    Outer(crate::arena::ABytes),
}

/// The name of the aggregate `e` itself calls (not a window call, nor
/// the scalar `min` / `max` of several arguments).
#[cfg(feature = "error_text")]
pub(crate) fn agg_call(e: &Expr, arena: &Arena) -> Option<crate::arena::ABytes> {
    let Expr::Func {
        name, args, clause, ..
    } = e
    else {
        return None;
    };
    #[cfg(feature = "window")]
    if clause.as_ref().is_some_and(|c| c.over.is_some()) {
        return None;
    }
    #[cfg(not(feature = "window"))]
    let _ = clause;
    let n = handle_bytes(arena, *name);
    #[cfg(feature = "functions")]
    if let Some(notes) = arena.functions() {
        use crate::function::{Found, Shape};
        match notes.functions.find(n, args.len()) {
            Found::Fn(_, shape) => return (shape != Shape::Scalar).then_some(*name),
            Found::Removed => return None,
            Found::No => {}
        }
    }
    let k = agg_kind(n)?;
    let scalar = matches!(k, AggKind::Min | AggKind::Max) && args.len() > 1;
    (!scalar).then_some(*name)
}

/// The aggregate `e` calls, or that the item of `items` it is an alias
/// of does; the alias comes with it.
#[cfg(feature = "error_text")]
fn agg_named(
    e: &Expr,
    items: &[crate::sql::SelectItem],
    arena: &Arena,
) -> Option<(crate::arena::ABytes, Option<crate::arena::ABytes>)> {
    if let Some(n) = agg_call(e, arena) {
        return Some((n, None));
    }
    let Expr::Column {
        table: None, name, ..
    } = e
    else {
        return None;
    };
    let n = handle_bytes(arena, *name);
    items.iter().find_map(|i| {
        let crate::sql::SelectItem::Expr(x, Some(a), _) = i else {
            return None;
        };
        if !eq_ci(handle_bytes(arena, *a), n) {
            return None;
        }
        let mut agg = None;
        crate::rules::expr_any(x, &mut |y| {
            agg = agg_call(y, arena);
            agg.is_some()
        });
        agg.map(|g| (g, Some(*name)))
    })
}

#[cfg(feature = "error_text")]
fn find_misuse(
    e: &Expr,
    items: &[crate::sql::SelectItem],
    arena: &Arena,
    outer: bool,
) -> Option<Misuse> {
    let mut out = None;
    let mut first = None;
    crate::rules::expr_any(e, &mut |x| {
        let Some((agg, alias)) = agg_named(x, items, arena) else {
            return false;
        };
        if first.is_none() {
            first = Some(agg);
        }
        if alias.is_some() {
            return false;
        }
        crate::rules::expr_any(x, &mut |y| {
            if core::ptr::eq(x, y) {
                return false;
            }
            out = agg_named(y, items, arena).map(|(n, a)| match a {
                Some(a) => Misuse::Aliased(a),
                None => Misuse::Nested(n),
            });
            out.is_some()
        })
    });
    out.or(first.filter(|_| outer).map(Misuse::Outer))
}

/// `find_misuse` in the subqueries of `e`.
#[cfg(feature = "error_text")]
fn sub_misuse(
    e: &Expr,
    items: &[crate::sql::SelectItem],
    arena: &Arena,
    outer: bool,
) -> Option<Misuse> {
    let mut out = None;
    crate::rules::expr_any(e, &mut |x| {
        let (Expr::InSubquery(_, s, _) | Expr::ScalarSubquery(s) | Expr::ExistsSubquery(s)) = x
        else {
            return false;
        };
        for core in core::iter::once(&**s).chain(s.compound.iter().map(|(_, c)| c)) {
            let own = core.items.iter().filter_map(|i| match i {
                crate::sql::SelectItem::Expr(x, ..) => Some(x),
                _ => None,
            });
            let parts = own
                .chain(core.filter.iter())
                .chain(core.group_by.iter())
                .chain(core.having.iter())
                .chain(core.order_by.iter().map(|(x, _)| x));
            for p in parts {
                out = find_misuse(p, items, arena, outer)
                    .or_else(|| sub_misuse(p, items, arena, outer));
                if out.is_some() {
                    return true;
                }
            }
        }
        false
    });
    out
}

/// Note the pin's message for an aggregate that `e` may not hold (v0.17,
/// #54, `error_text`): its resolver's `misuse of aggregate function f()`,
/// or, for one it finds only as it generates code (`coded`: a query that
/// aggregates elsewhere), `misuse of aggregate: f()`. `items` are the
/// result columns whose aliases `e` may read.
#[cfg(feature = "error_text")]
pub(crate) fn note_misuse(
    arena: &Arena,
    key: crate::error::Key,
    e: &Expr,
    items: &[crate::sql::SelectItem],
    coded: bool,
) {
    let (m, coded) = match find_misuse(e, items, arena, true) {
        Some(m) => (Some(m), coded),
        None => (sub_misuse(e, items, arena, true), true),
    };
    say_misuse(arena, key, m, coded);
}

#[cfg(feature = "error_text")]
fn say_misuse(arena: &Arena, key: crate::error::Key, m: Option<Misuse>, coded: bool) {
    use crate::error::Nm;
    let name = |h| handle_bytes(arena, h);
    match m {
        Some(Misuse::Aliased(a)) => arena.say(
            key,
            None,
            format_args!("misuse of aliased aggregate {}", Nm(name(a))),
        ),
        Some(Misuse::Outer(n)) if coded => arena.say(
            key,
            Some(name(n)),
            format_args!("misuse of aggregate: {}()", Nm(name(n))),
        ),
        Some(Misuse::Outer(n) | Misuse::Nested(n)) => arena.say(
            key,
            Some(name(n)),
            format_args!("misuse of aggregate function {}()", Nm(name(n))),
        ),
        None => {}
    }
}

/// `note_misuse` for a SELECT refused as a whole: an aggregate inside
/// another's arguments, else one in the ORDER BY of a query that does
/// not aggregate.
#[cfg(feature = "error_text")]
pub(crate) fn note_stmt_misuse(arena: &Arena, stmt: &crate::sql::SelectStmt) {
    let own = stmt.items.iter().filter_map(|i| match i {
        crate::sql::SelectItem::Expr(x, ..) => Some(x),
        _ => None,
    });
    let items = stmt.items.as_slice();
    let order = || stmt.order_by.iter().map(|(x, _)| x);
    let m = own
        .chain(stmt.having.iter())
        .chain(order())
        .find_map(|e| {
            find_misuse(e, items, arena, false).or_else(|| sub_misuse(e, items, arena, false))
        })
        .or_else(|| order().find_map(|e| find_misuse(e, items, arena, true)));
    let key = crate::error::Key::Schema(SchemaKind::MisusedAggregate);
    say_misuse(arena, key, m, true);
}

/// The name of the first call in `e` of a function that is not
/// deterministic, or of a clock keyword.
#[cfg(feature = "error_text")]
pub(crate) fn nondet_name<'a>(e: &Expr, arena: &'a Arena) -> Option<&'a [u8]> {
    let mut out = None;
    crate::rules::expr_any(e, &mut |x| {
        if let Expr::Func { name, args, .. } = x {
            let n = handle_bytes(arena, *name);
            #[cfg(feature = "functions")]
            let own = arena
                .functions()
                .and_then(|a| match a.functions.find(n, args.len()) {
                    crate::function::Found::Fn(f, _) => Some(ScalarFn::User(f)),
                    _ => None,
                });
            #[cfg(not(feature = "functions"))]
            let own = {
                let _ = args;
                None
            };
            if own
                .or_else(|| scalar_fn(n))
                .is_some_and(ScalarFn::nondeterministic)
            {
                out = Some(n);
            }
        }
        out.is_some()
    });
    out
}

/// Note the aggregate, or alias of one, in another's arguments, ORDER
/// BY or FILTER.
#[cfg(feature = "error_text")]
fn note_nested(
    arena: &Arena,
    args: &[Expr],
    clause: Option<&crate::sql::ast::FuncClause>,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
) {
    let mut m = None;
    let mut find = |x: &Expr| {
        m = agg_call(x, arena).map(Misuse::Nested);
        if m.is_none()
            && let Expr::Column {
                table: None, name, ..
            } = x
        {
            let n = handle_bytes(arena, *name);
            m = core::iter::once(cur)
                .chain(enclosing.iter())
                .flat_map(|g| g.aliases.iter())
                .any(|(a, r)| eq_ci(a.as_slice(), n) && has_agg(r))
                .then_some(Misuse::Aliased(*name));
        }
        m.is_some()
    };
    let _ = args
        .iter()
        .chain(
            clause
                .iter()
                .flat_map(|c| c.order_by.iter().map(|(x, _)| x).chain(c.filter.iter())),
        )
        .any(|e| crate::rules::expr_any(e, &mut find));
    let key = crate::error::Key::Schema(SchemaKind::MisusedAggregate);
    say_misuse(arena, key, m, false);
}

/// The pin's "misuse of aggregate" for one that `e` may not hold
/// (`note_misuse`).
#[inline(always)]
#[cfg_attr(not(feature = "error_text"), allow(unused_variables))]
pub(crate) fn agg_misuse<E>(
    arena: &Arena,
    e: &Expr,
    items: &[crate::sql::SelectItem],
    coded: bool,
) -> Error<E> {
    #[cfg(feature = "error_text")]
    note_misuse(
        arena,
        crate::error::Key::Schema(SchemaKind::MisusedAggregate),
        e,
        items,
        coded,
    );
    Error::Schema {
        kind: SchemaKind::MisusedAggregate,
    }
}

/// The aggregate a function name calls, if any.
pub(crate) fn agg_kind(name: &[u8]) -> Option<AggKind> {
    const AGGS: &[(&[u8], AggKind)] = &[
        (b"count", AggKind::Count),
        (b"sum", AggKind::Sum),
        (b"avg", AggKind::Avg),
        (b"total", AggKind::Total),
        (b"min", AggKind::Min),
        (b"max", AggKind::Max),
        (b"group_concat", AggKind::GroupConcat),
        #[cfg(feature = "sql")]
        (b"string_agg", AggKind::GroupConcat),
        #[cfg(feature = "sql")]
        (b"median", AggKind::Median),
        #[cfg(feature = "sql")]
        (b"percentile", AggKind::Percentile),
        #[cfg(feature = "sql")]
        (b"percentile_cont", AggKind::PercentileCont),
        #[cfg(feature = "sql")]
        (b"percentile_disc", AggKind::PercentileDisc),
    ];
    let k = AGGS.iter().find(|(n, _)| eq_ci(name, n)).map(|(_, k)| *k);
    #[cfg(feature = "json")]
    if k.is_none() {
        return crate::json::JsonAgg::lookup(name).map(AggKind::Json);
    }
    k
}

/// A JSON aggregate's argument layout (v0.16, `json`): its own
/// arguments (the first `nargs` of `all`; the ORDER BY keys and
/// FILTER follow) become the per-row JSON text the fold joins —
/// `Frag(x)` for an array (the value itself first under DISTINCT,
/// which tests it), `ObjFrag(label, value)` for an object. Returns
/// the new argument count.
#[cfg(feature = "json")]
pub(crate) fn json_agg_args(
    a: crate::json::JsonAgg,
    distinct: bool,
    nargs: usize,
    all: &mut AVec<RExpr>,
) -> usize {
    let n = nargs.min(all.len());
    let mut own = core::mem::take(all);
    let rest = own.split_off(n);
    let mut out: AVec<RExpr> = AVec::new();
    if distinct && !a.object {
        out.extend_cloned(own.as_slice());
    }
    for x in own.as_mut_slice() {
        crate::jsub::carry(x);
    }
    out.push(RExpr::Scalar(ScalarFn::Json(a.frag_fn()), own));
    let k = out.len();
    out.append(rest);
    *all = out;
    k
}

/// `resolve_func` without the window rules.
#[allow(clippy::too_many_arguments)]
fn resolve_call_body<E>(
    name: &[u8],
    distinct: bool,
    star: bool,
    args: &[Expr],
    #[cfg(feature = "sql")] clause: Option<&crate::sql::ast::FuncClause>,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    // `rtreecheck([schema,] table)` (v0.16, `rtree`) reads the
    // database: it runs as the scalar subquery `(SELECT * FROM
    // <check source>(args))` over the internal one-row source that
    // performs the check (`vtab::Module::Check`).
    #[cfg(feature = "rtree")]
    if eq_ci(name, b"rtreecheck") && !star {
        if args.is_empty() || args.len() > 2 {
            return Err(Error::Schema {
                kind: SchemaKind::WrongArgumentCount,
            });
        }
        let t = arena.alloc_copy_handle(crate::vtab::CHECK_NAME)?;
        let mut sel = crate::sql::parser::star_select(t, None, None, AVec::new(), arena);
        if let Some(f) = sel.from.as_mut_slice().first_mut() {
            let mut a = AVec::new();
            for e in args.iter() {
                a.push(e.clone());
            }
            f.args = Some(a);
        }
        return resolve_node::<E>(
            &Expr::ScalarSubquery(Box::new(sel)),
            arena,
            cur,
            enclosing,
            planner,
        );
    }
    // CURRENT_TIME / CURRENT_DATE / CURRENT_TIMESTAMP without the
    // `datetime` leaf (v0.16): the clock pseudo-columns a DEFAULT
    // expression resolves against (`rules::prepare_default`);
    // anywhere else there are none, and the keyword is refused.
    #[cfg(not(feature = "datetime"))]
    if args.is_empty()
        && !star
        && let Some(col) = crate::rules::ctime_column(name)
    {
        return resolve_column::<E>(
            cur,
            enclosing,
            None,
            col,
            #[cfg(feature = "sql")]
            0,
        )
        .map_err(|_| Error::Schema {
            kind: SchemaKind::UnknownFunction,
        });
    }
    // The FTS3 / FTS4 ones (leaf `fts4`), which take any column of the
    // table where they are resolved.
    #[cfg(feature = "fts4")]
    if let Some(a) = crate::fts3::aux::AuxFn::lookup(name)
        && !star
    {
        let (lo, hi) = arity(ScalarFn::Fts3(a));
        if args.len() < lo || args.len() > hi {
            return Err(crate::error::named_err!(
                @at name;
                arena,
                WrongArgumentCount,
                b"wrong number of arguments to function ",
                name,
                b"()"
            ));
        }
        let mut r = resolve_args::<E>(args, arena, cur, enclosing, &mut *planner)?;
        let col = match r.as_slice().first() {
            Some(RExpr::Column(slot, ..)) => {
                core::iter::once(cur).chain(enclosing.iter()).find_map(|g| {
                    g.sources
                        .iter()
                        .zip(g.offsets.iter())
                        .filter(|(s, _)| s.fts3)
                        .find_map(|(s, off)| {
                            let c = slot.checked_sub(*off)?;
                            (c < s.columns.len()).then(|| (s.fts_col == Some(c), s, *off))
                        })
                })
            }
            _ => None,
        };
        if let Some((table, s, off)) = col {
            r[0] = if table {
                RExpr::Column(off + s.columns.len() - 1, Affinity::Blob, None)
            } else {
                RExpr::Literal(OwnedValue::Null)
            };
            return Ok(RExpr::Scalar(ScalarFn::Fts3(a), r));
        }
        if a != crate::fts3::aux::AuxFn::Snippet {
            r[0] = RExpr::Literal(OwnedValue::Integer(-1));
            return Ok(RExpr::Scalar(ScalarFn::Fts3(a), r));
        }
    }
    // The FTS5 auxiliary functions (v0.16, `fts5`): the first
    // argument must be a full-text table's hidden column, as the
    // pin's xFindFunction overloading requires.
    #[cfg(feature = "fts5")]
    if let Some(a) = crate::fts5::aux::AuxFn::lookup(name)
        && !star
    {
        let r = resolve_args::<E>(args, arena, cur, enclosing, &mut *planner)?;
        let hidden = |slot: usize| {
            core::iter::once(cur).chain(enclosing.iter()).any(|g| {
                g.sources.iter().zip(g.offsets.iter()).any(|(s, off)| {
                    #[cfg(feature = "fts4")]
                    if s.fts3 {
                        return false;
                    }
                    s.fts_col.is_some_and(|c| off + c == slot)
                })
            })
        };
        if !matches!(r.as_slice().first(), Some(RExpr::Column(slot, ..)) if hidden(*slot)) {
            return Err(crate::error::says!(
                @at name;
                arena,
                Fts5Context,
                "unable to use function {} in the requested context",
                crate::error::Nm(name)
            ));
        }
        return Ok(RExpr::Scalar(ScalarFn::Fts5(a), r));
    }
    let agg = agg_kind(name);
    // The aggregate clauses on anything but an aggregate (v0.16,
    // `sql`): the pin refuses them at prepare. min / max with
    // several arguments are the scalar forms.
    #[cfg(feature = "sql")]
    if let Some(c) = clause
        // (An unknown name is refused as one, below.)
        && (cfg!(not(feature = "error_text")) || agg.is_some() || scalar_fn(name).is_some())
        && (agg.is_none() || (matches!(agg, Some(AggKind::Min | AggKind::Max)) && args.len() > 1))
    {
        return Err(if c.order_by.is_empty() {
            crate::error::says!(
                @at name;
                arena,
                FilterNonAggregate,
                "FILTER may not be used with non-aggregate {}()",
                crate::error::Nm(name)
            )
        } else {
            crate::error::says!(
                @at name;
                arena,
                OrderByNonAggregate,
                "ORDER BY may not be used with non-aggregate {}()",
                crate::error::Nm(name)
            )
        });
    }
    if let Some(kind) = agg {
        return resolve_agg::<E>(
            kind,
            name,
            distinct,
            star,
            args,
            #[cfg(feature = "sql")]
            clause,
            arena,
            cur,
            enclosing,
            planner,
        );
    }
    let Some(f) = scalar_fn(name) else {
        return Err(crate::error::named_err!(
            @at name;
            arena,
            UnknownFunction,
            b"no such function: ",
            name
        ));
    };
    #[cfg(feature = "sql")]
    let want = if f == ScalarFn::Likely {
        let n = if eq_ci(name, b"likelihood") { 2 } else { 1 };
        (n, n)
    } else {
        arity(f)
    };
    #[cfg(not(feature = "sql"))]
    let want = arity(f);
    // `ifnull` is coalesce with exactly two arguments on the pin
    // (v0.16 review fix: `ifnull(1)` / `ifnull(NULL, NULL, 5)`
    // used to run).
    let want = if f == ScalarFn::Coalesce && eq_ci(name, b"ifnull") {
        (2, 2)
    } else {
        want
    };
    // `f(*)` is `f()` for a scalar function and DISTINCT is
    // ignored, as on the pin (v0.16, `sql`): `random(*)`,
    // `printf(*)` (NULL), `abs(DISTINCT -1)` (1). The argument
    // count is checked as for the plain call (`abs(*)` errors).
    #[cfg(not(feature = "sql"))]
    if star || distinct {
        return Err(Error::Unsupported);
    }
    if args.len() < want.0 || args.len() > want.1 {
        return Err(crate::error::named_err!(
            @at name;
            arena,
            WrongArgumentCount,
            b"wrong number of arguments to function ",
            name,
            b"()"
        ));
    }
    // likelihood(X, P): P must be a REAL literal in 0.0 ..= 1.0
    // (the pin's `TK_FLOAT` test; `-0.0` and integers fail).
    #[cfg(feature = "sql")]
    if f == ScalarFn::Likely
        && args.len() == 2
        && !matches!(args.get(1), Some(Expr::Literal(Literal::Real(r)))
            if (0.0..=1.0).contains(r) && !r.is_sign_negative())
    {
        return Err(crate::error::says!(
            @at name;
            arena,
            LikelihoodNotConstant,
            "second argument to likelihood() must be a constant between 0.0 and 1.0"
        ));
    }
    #[allow(unused_mut)]
    let mut rargs = resolve_args::<E>(args, arena, cur, enclosing, &mut *planner)?;
    // likely(X) / unlikely(X) carry their probability as likelihood's
    // second argument (0.9375 / 0.0625: the pin's tuning), which the
    // planner reads as the term's truth probability (v0.17 review
    // fix; `EP_Unlikely`).
    #[cfg(feature = "planner")]
    if f == ScalarFn::Likely && rargs.len() == 1 {
        let p = if name.first().is_some_and(|c| c.eq_ignore_ascii_case(&b'u')) {
            0.0625
        } else {
            0.9375
        };
        rargs.push(RExpr::Literal(OwnedValue::Real(p)));
    }
    #[cfg(feature = "json")]
    if matches!(f, ScalarFn::Json(j) if j.op.reads_subtype()) {
        for x in rargs.as_mut_slice() {
            crate::jsub::carry(x);
        }
    }
    Ok(RExpr::Scalar(f, rargs))
}

/// A call of the aggregate `kind`, spelled `name`.
#[cfg_attr(feature = "functions", inline(never))]
#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(feature = "sql"), allow(unused_variables))]
fn resolve_agg<E>(
    kind: AggKind,
    name: &[u8],
    distinct: bool,
    star: bool,
    args: &[Expr],
    #[cfg(feature = "sql")] clause: Option<&crate::sql::ast::FuncClause>,
    arena: &Arena,
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    planner: SubPlanner<'_, E>,
) -> Result<RExpr, E> {
    // min/max with several arguments are the scalar forms.
    if matches!(kind, AggKind::Min | AggKind::Max) && args.len() > 1 {
        let f = if kind == AggKind::Min {
            ScalarFn::MinN
        } else {
            ScalarFn::MaxN
        };
        return Ok(RExpr::Scalar(
            f,
            resolve_args::<E>(args, arena, cur, enclosing, &mut *planner)?,
        ));
    }
    let want = match kind {
        AggKind::GroupConcat => {
            #[cfg(feature = "sql")]
            if eq_ci(name, b"string_agg") {
                (2, 2)
            } else {
                (1, 2)
            }
            #[cfg(not(feature = "sql"))]
            (1, 2)
        }
        // `count()` is `count(*)` on the pin (v0.16, `sql`).
        #[cfg(feature = "sql")]
        AggKind::Count => (0, 1),
        #[cfg(feature = "sql")]
        AggKind::Percentile | AggKind::PercentileCont | AggKind::PercentileDisc => (2, 2),
        #[cfg(feature = "json")]
        AggKind::Json(j) => (j.nargs(), j.nargs()),
        // (The registry matched the count; `f(*)` is `f()`.)
        #[cfg(feature = "functions")]
        AggKind::User(_) => (0, usize::MAX),
        _ => (1, 1),
    };
    #[cfg(feature = "functions")]
    let star = star && !matches!(kind, AggKind::User(_));
    if (star && kind != AggKind::Count) || (!star && (args.len() < want.0 || args.len() > want.1)) {
        return Err(crate::error::named_err!(
            @at name;
            arena,
            WrongArgumentCount,
            b"wrong number of arguments to function ",
            name,
            b"()"
        ));
    }
    // The pin's "DISTINCT aggregates must have exactly one
    // argument" (v0.16, ungated: `group_concat(DISTINCT x,
    // ',')` used to run), checked after the argument count.
    if distinct && args.len() != 1 {
        return Err(Error::Schema {
            kind: SchemaKind::DistinctAggregateArgs,
        });
    }
    #[cfg(feature = "functions")]
    let star = star || (args.is_empty() && !matches!(kind, AggKind::User(_)));
    #[cfg(not(feature = "functions"))]
    let star = star || args.is_empty();
    let all = resolve_args::<E>(args, arena, cur, enclosing, &mut *planner)?;
    #[cfg(feature = "sql")]
    let mut all = all;
    // min / max take no ORDER BY on the pin, but only its code
    // generator ignores it: the keys are resolved (so their
    // errors stand) and every resolver walk — ownership and
    // the nested-aggregate misuse check — still reads them
    // (review fix: `(SELECT max(o.x ORDER BY i.y) FROM i)`
    // became the outer query's aggregate, and `max(x ORDER BY
    // count(*))` ran). They are held here, outside the node.
    #[cfg(feature = "sql")]
    let mut ignored: AVec<RExpr> = AVec::new();
    #[cfg(feature = "sql")]
    let ext = match clause {
        None => None,
        Some(c) => {
            let nargs = all.len();
            let minmax = matches!(kind, AggKind::Min | AggKind::Max);
            let mut order = AVec::new();
            for (k, o) in c.order_by.iter() {
                let r = resolve_node::<E>(k, arena, cur, enclosing, &mut *planner)?;
                if minmax {
                    ignored.push(r);
                    continue;
                }
                let mut o = *o;
                o.coll = expr_coll(&r).unwrap_or_default();
                order.push(o);
                all.push(r);
            }
            let unique = distinct
                && nargs == 1
                && order.len() == 1
                && matches!((all.as_slice().first(), all.as_slice().get(1)), (Some(a), Some(b)) if same_expr(a, b));
            let filter = match &c.filter {
                Some(f) => {
                    all.push(resolve_node::<E>(f, arena, cur, enclosing, &mut *planner)?);
                    true
                }
                None => false,
            };
            if order.is_empty() && !filter {
                None
            } else {
                Some(Box::new(AggExt {
                    nargs,
                    order,
                    filter,
                    unique,
                    #[cfg(feature = "explain")]
                    string_agg: eq_ci(name, b"string_agg"),
                }))
            }
        }
    };
    // An aggregate directly inside another's arguments (and,
    // v0.16, its ORDER BY or FILTER) is the pin's "misuse of
    // aggregate function" whichever query owns either (its
    // resolver clears NC_AllowAgg while it walks an
    // aggregate's arguments): `sum(max(a))`, and `(SELECT
    // sum(c + max(t.a)) FROM u)`, where sum belongs to u and
    // max to t (review fix: the latter returned a value).
    #[cfg(feature = "sql")]
    let ignored = ignored.as_slice();
    #[cfg(not(feature = "sql"))]
    let ignored: &[RExpr] = &[];
    if all.iter().chain(ignored.iter()).any(has_direct_agg) {
        #[cfg(feature = "error_text")]
        note_nested(arena, args, clause, cur, enclosing);
        return Err(Error::Schema {
            kind: SchemaKind::MisusedAggregate,
        });
    }
    // The owner reads every part: an aggregate whose FILTER or
    // ORDER BY (min / max's ignored one included) names an
    // inner source belongs to the inner query, as on the pin.
    let lvl = agg_level(all.as_slice(), ignored, cur, enclosing);
    #[cfg(feature = "json")]
    let mut ext = ext;
    #[cfg(feature = "json")]
    if let AggKind::Json(j) = kind {
        let nargs = ext.as_ref().map_or(all.len(), |x| x.nargs);
        let k = json_agg_args(j, distinct, nargs, &mut all);
        if let Some(x) = ext.as_mut() {
            x.nargs = k;
        }
    }
    Ok(RExpr::Agg {
        kind,
        marks: AggMarks::new(distinct, star),
        args: all,
        lvl,
        #[cfg(feature = "sql")]
        ext,
        #[cfg(feature = "sql")]
        end: if lvl == 0 {
            (0, 0)
        } else {
            let (cw, cs) = cur.end();
            let (ew, es) = ScopeGroup::stack_end(enclosing);
            slot_pair(cw.max(ew), cs.max(es)).ok_or(Error::Unsupported)?
        },
    })
}

/// Whether two resolved expressions are the same expression in
/// the pin's `sqlite3ExprCompare` sense (v0.16, `sql`; used for
/// the DISTINCT aggregate whose ORDER BY is its argument): the
/// same column (whatever qualifier named it), literal, operator,
/// function or COLLATE, recursively. Anything else — CASE,
/// subqueries, lists — compares unequal (the general form).
/// Also decides whether an ORDER BY names the GROUP BY terms
/// (`session::group_cap`).
pub fn same_expr(a: &RExpr, b: &RExpr) -> bool {
    let all = |x: &[RExpr], y: &[RExpr]| {
        x.len() == y.len() && x.iter().zip(y.iter()).all(|(p, q)| same_expr(p, q))
    };
    match (a, b) {
        (RExpr::Literal(x), RExpr::Literal(y)) => match (x, y) {
            (OwnedValue::Null, OwnedValue::Null) => true,
            (OwnedValue::Integer(p), OwnedValue::Integer(q)) => p == q,
            (OwnedValue::Real(p), OwnedValue::Real(q)) => p.to_bits() == q.to_bits(),
            (OwnedValue::Text(p), OwnedValue::Text(q))
            | (OwnedValue::Blob(p), OwnedValue::Blob(q)) => p.as_slice() == q.as_slice(),
            _ => false,
        },
        (RExpr::Column(i, _, c), RExpr::Column(j, _, d)) => i == j && c == d,
        (RExpr::Rowid(i), RExpr::Rowid(j)) => i == j,
        (RExpr::Binary(o, x1, y1), RExpr::Binary(p, x2, y2)) => {
            o == p && same_expr(x1, x2) && same_expr(y1, y2)
        }
        (RExpr::Neg(x), RExpr::Neg(y))
        | (RExpr::Pos(x), RExpr::Pos(y))
        | (RExpr::Not(x), RExpr::Not(y)) => same_expr(x, y),
        (RExpr::IsNull(x, n), RExpr::IsNull(y, m)) => n == m && same_expr(x, y),
        (RExpr::Cast(x, f), RExpr::Cast(y, g)) => f == g && same_expr(x, y),
        (RExpr::Collate(x, c, i), RExpr::Collate(y, d, j)) => c == d && i == j && same_expr(x, y),
        (RExpr::Scalar(f, x), RExpr::Scalar(g, y)) => f == g && all(x.as_slice(), y.as_slice()),
        (RExpr::Between(x, p, q, n), RExpr::Between(y, r, s, m)) => {
            n == m && same_expr(x, y) && same_expr(p, r) && same_expr(q, s)
        }
        (RExpr::InList(x, l, n, _), RExpr::InList(y, r, m, _)) => {
            n == m && same_expr(x, y) && all(l.as_slice(), r.as_slice())
        }
        // (v0.17: CASE and LIKE too, as the pin's sqlite3ExprCompare.)
        (RExpr::Like(x1, y1, n), RExpr::Like(x2, y2, m)) => {
            n == m && same_expr(x1, x2) && same_expr(y1, y2)
        }
        (
            RExpr::Case {
                base: b1,
                whens: w1,
                otherwise: o1,
            },
            RExpr::Case {
                base: b2,
                whens: w2,
                otherwise: o2,
            },
        ) => {
            let opt = |x: &Option<Box<RExpr>>, y: &Option<Box<RExpr>>| match (x, y) {
                (None, None) => true,
                (Some(p), Some(q)) => same_expr(p, q),
                _ => false,
            };
            opt(b1, b2)
                && opt(o1, o2)
                && w1.len() == w2.len()
                && w1
                    .iter()
                    .zip(w2.iter())
                    .all(|((p, q), (r, t))| same_expr(p, r) && same_expr(q, t))
        }
        // Aggregates (v0.16 review fix, `window`): two windows over
        // groups ordered or partitioned by the same aggregate
        // (`OVER (ORDER BY sum(v))`) are the same window.
        #[cfg(feature = "window")]
        (
            RExpr::Agg {
                kind: k1,
                marks: m1,
                args: a1,
                lvl: l1,
                ext: e1,
                ..
            },
            RExpr::Agg {
                kind: k2,
                marks: m2,
                args: a2,
                lvl: l2,
                ext: e2,
                ..
            },
        ) => {
            k1 == k2
                && m1.0 | AggMarks::ALIAS.0 == m2.0 | AggMarks::ALIAS.0
                && l1 == l2
                && match (e1, e2) {
                    (None, None) => true,
                    (Some(x), Some(y)) => {
                        x.nargs == y.nargs
                            && x.filter == y.filter
                            && x.unique == y.unique
                            && x.order.as_slice() == y.order.as_slice()
                    }
                    _ => false,
                }
                && all(a1.as_slice(), a2.as_slice())
        }
        _ => false,
    }
}

/// The owner level of an aggregate with resolved arguments
/// `args` and `extra` (parts walked but not kept: min / max's
/// ORDER BY keys) (v0.16, the pin's `sqlite3ReferencesSrcList`
/// walk):
/// 0 when they reference the current query's sources or no
/// column at all, else 1 + the index (nearest first) of the
/// nearest enclosing scope they reference. References past the
/// current query's end belong to subqueries nested in the
/// arguments and do not count, nor do references to a group
/// that cannot own aggregates (`ScopeGroup::agg_owner`).
fn agg_level(args: &[RExpr], extra: &[RExpr], cur: &ScopeGroup, enclosing: &[ScopeGroup]) -> u8 {
    let band = |g: &ScopeGroup| {
        let (we, se) = g.end();
        RefRange {
            w: (g.offsets.as_slice().first().copied().unwrap_or(we), we),
            s: (g.first_src, se),
        }
    };
    let refs = |g: &ScopeGroup| {
        let r = band(g);
        args.iter()
            .chain(extra.iter())
            .any(|a| expr_refs_range(a, &r))
    };
    if refs(cur) {
        return 0;
    }
    for (k, g) in enclosing.iter().enumerate() {
        if g.agg_owner && refs(g) {
            return u8::try_from(k.saturating_add(1)).unwrap_or(u8::MAX);
        }
    }
    0
}

/// Visit, in pre-order, every aggregate node in `e` that
/// belongs to the query `d` subquery levels out from `e`'s own
/// (v0.16): at depth 0 the expression's own aggregates, and
/// inside nested subquery plans (depth + 1 per level; derived
/// tables and compound cores share their plan's depth) those
/// whose `lvl` reaches back to it. `f` gets the node and the
/// depth it was found at.
pub fn visit_aggs<'x>(e: &'x RExpr, d: u8, f: &mut dyn FnMut(&'x RExpr, u8)) {
    visit_all_aggs(e, d, &mut |a, dd| {
        if matches!(a, RExpr::Agg { lvl, .. } if *lvl == dd) {
            f(a, dd);
        }
    });
}

/// Whether plan `p` holds an aggregate that an enclosing query
/// owns, other than an inert one (v0.16 review fix): its value
/// changes per owner group, so the plan is correlated even with
/// no column reference (`HAVING (SELECT s) > 1` over `count(*)
/// AS s` was cached as uncorrelated, one count for every group).
pub fn plan_has_foreign_agg(p: &SubPlan) -> bool {
    let mut any = false;
    visit_plan_all_aggs(p, 0, &mut |a, d| {
        any |=
            matches!(a, RExpr::Agg { lvl, marks, .. } if *lvl > d && !marks.has(AggMarks::INERT));
    });
    any
}

/// `visit_aggs` without the owner filter: every aggregate node,
/// with the subquery depth it was found at (v0.16).
fn visit_all_aggs<'x>(e: &'x RExpr, d: u8, f: &mut dyn FnMut(&'x RExpr, u8)) {
    let visit_aggs = visit_all_aggs;
    let visit_plan_aggs = visit_plan_all_aggs;
    match e {
        RExpr::Agg { args, .. } => {
            f(e, d);
            for a in args.iter() {
                visit_aggs(a, d, f);
            }
        }
        RExpr::SubScalar(p) | RExpr::SubExists(p) => visit_plan_aggs(p, d.saturating_add(1), f),
        RExpr::InSub(x, p, _) => {
            visit_aggs(x, d, f);
            visit_plan_aggs(p, d.saturating_add(1), f);
        }
        RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_) => {}
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => {
            visit_aggs(a, d, f);
            visit_aggs(b, d, f);
        }
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => visit_aggs(a, d, f),
        RExpr::InList(x, l, ..) => {
            visit_aggs(x, d, f);
            for i in l.iter() {
                visit_aggs(i, d, f);
            }
        }
        RExpr::Between(x, a, b, _) => {
            visit_aggs(x, d, f);
            visit_aggs(a, d, f);
            visit_aggs(b, d, f);
        }
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            if let Some(b) = base {
                visit_aggs(b, d, f);
            }
            for (w, t) in whens.iter() {
                visit_aggs(w, d, f);
                visit_aggs(t, d, f);
            }
            if let Some(o) = otherwise {
                visit_aggs(o, d, f);
            }
        }
        RExpr::Scalar(_, args) | RExpr::Win(_, args) => {
            for a in args.iter() {
                visit_aggs(a, d, f);
            }
        }
    }
}

/// `visit_all_aggs` over every expression of a plan (v0.16).
fn visit_plan_all_aggs<'x>(p: &'x SubPlan, d: u8, f: &mut dyn FnMut(&'x RExpr, u8)) {
    let visit_aggs = visit_all_aggs;
    let visit_plan_aggs = visit_plan_all_aggs;
    for s in p.sources.iter() {
        if let Some(on) = &s.on {
            visit_aggs(on, d, f);
        }
        if let Some(dp) = &s.derived {
            visit_plan_aggs(dp, d, f);
        }
    }
    for e in p.items.iter() {
        visit_aggs(e, d, f);
    }
    if let Some(e) = &p.filter {
        visit_aggs(e, d, f);
    }
    for e in p.group_by.iter() {
        visit_aggs(e, d, f);
    }
    if let Some(e) = &p.having {
        visit_aggs(e, d, f);
    }
    for (e, _) in p.order_by.iter() {
        visit_aggs(e, d, f);
    }
    for row in p.values.iter() {
        for e in row.iter() {
            visit_aggs(e, d, f);
        }
    }
    for (_, t) in p.compound.iter() {
        visit_plan_aggs(t, d, f);
    }
}

/// Whether a resolved expression holds an aggregate of its own
/// query: one directly in it, or (v0.16) one inside a nested
/// subquery whose arguments reference only this query's columns
/// (`visit_aggs`). Aggregates a subquery owns are not this
/// query's, and neither are the inert ones of an EXISTS
/// subquery's result list (see `AggMarks::INERT`).
pub fn has_agg(e: &RExpr) -> bool {
    let mut any = false;
    visit_aggs(e, 0, &mut |a, _| any |= !is_inert(a));
    any
}

/// `has_agg` counting inert aggregates too (v0.16 review fix):
/// whether a result-list term makes its query an aggregate
/// query. On the pin `SELECT EXISTS(SELECT max(t.a) FROM u)
/// FROM t` aggregates t to one row, though the EXISTS never
/// evaluates max(t.a).
pub fn has_result_agg(e: &RExpr) -> bool {
    let mut any = false;
    visit_aggs(e, 0, &mut |_, _| any = true);
    any
}

/// Whether `e` is an inert aggregate node (`AggMarks::INERT`).
fn is_inert(e: &RExpr) -> bool {
    matches!(e, RExpr::Agg { marks, .. } if marks.has(AggMarks::INERT))
}

/// Mark the enclosing queries' aggregates in an EXISTS
/// subquery's result list and ORDER BY inert (v0.16 review
/// fix; the pin never evaluates those terms of an EXISTS, so
/// `WHERE EXISTS (SELECT max(t.a) FROM u)` runs, and is true
/// when u has rows — the EXISTS is not an aggregate query of
/// its own). Only a plan whose compound operators are all
/// UNION / UNION ALL qualifies (every core of it, which keeps
/// its emptiness): under INTERSECT / EXCEPT the values decide
/// the result and the pin reports the misuse.
pub fn mark_exists_inert(p: &mut SubPlan) {
    if !p.compound.iter().all(|(op, _)| {
        matches!(
            op,
            crate::sql::CompoundOp::Union | crate::sql::CompoundOp::UnionAll
        )
    }) {
        return;
    }
    fn mark(e: &mut RExpr, d: u8) {
        let _ = walk_aggs_mut(e, d, &mut |a, dd| {
            if let RExpr::Agg { lvl, marks, .. } = a
                && *lvl > dd
            {
                marks.set(AggMarks::INERT, true);
            }
            Ok(false)
        });
    }
    fn core(p: &mut SubPlan) {
        for e in p.items.as_mut_slice() {
            mark(e, 0);
        }
        for (e, _) in p.order_by.as_mut_slice() {
            mark(e, 0);
        }
    }
    core(p);
    for (_, t) in p.compound.as_mut_slice() {
        core(t);
    }
    // The pin drops an EXISTS's ORDER BY and DISTINCT
    // (`IgnorableOrderby`, v0.17); a core with only UNION ALL to its
    // right computes no column (`Statement::dest`). Its UNIONs are
    // UNION ALL only under the LIMIT-1 shortcut (the parser's
    // `union_limit_one`; v0.17 review fix: with another LIMIT or an
    // OFFSET the pin merges, deduplicating every core's values).
    fn drop_order(p: &mut SubPlan) {
        p.order_by.clear();
        p.distinct = false;
    }
    drop_order(p);
    p.comp_order.clear();
    for (_, t) in p.compound.as_mut_slice() {
        drop_order(t);
    }
}

/// Whether a WHERE expression `e` holds an aggregate the pin
/// refuses there (v0.16): any of this query's own (directly or
/// inside a subquery), and — when this query is not an
/// aggregate query (`allow_foreign` false) — any enclosing
/// query's directly in it ("misuse of aggregate function": a
/// non-aggregate query's WHERE resolves with aggregates
/// disallowed).
pub fn where_agg(e: &RExpr, allow_foreign: bool) -> bool {
    has_agg(e)
        || (!allow_foreign
            && direct_agg(
                e,
                &|a| !matches!(a, RExpr::Agg { marks, .. } if marks.has(AggMarks::ALIAS)),
            ))
}

/// Whether `e` holds an aggregate node of any query outside a
/// nested subquery (v0.16).
fn has_direct_agg(e: &RExpr) -> bool {
    direct_agg(e, &|_| true)
}

/// Whether `e` holds an aggregate outside nested subqueries where
/// `eval` may not reach it (v0.17 review fix): an AND / OR, CASE or
/// IN-list operand, or an argument of coalesce / ifnull / iif /
/// likely. The pin steps every aggregate of a group whatever its
/// result terms read, so its group computes them all first
/// (`session::lazy_aggs`).
#[cfg(feature = "query")]
pub(crate) fn agg_skippable(e: &RExpr) -> bool {
    let f = agg_skippable;
    // (A lazy node's first operand is always computed.)
    let lazy = |first: &RExpr, rest: &[RExpr]| f(first) || rest.iter().any(has_direct_agg);
    match e {
        RExpr::Binary(BinOp::And | BinOp::Or, ..) | RExpr::Case { .. } => has_direct_agg(e),
        RExpr::InList(x, l, ..) => lazy(x, l.as_slice()),
        #[cfg(feature = "sql")]
        RExpr::Scalar(ScalarFn::Likely, args) => args
            .as_slice()
            .split_first()
            .is_some_and(|(a, r)| lazy(a, r)),
        RExpr::Scalar(ScalarFn::Coalesce | ScalarFn::Iif, args) => args
            .as_slice()
            .split_first()
            .is_some_and(|(a, r)| lazy(a, r)),
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => f(a) || f(b),
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => f(a),
        RExpr::Between(x, a, b, _) => f(x) || f(a) || f(b),
        RExpr::Scalar(_, args) => args.iter().any(f),
        _ => false,
    }
}

/// The aggregates a dropped ORDER BY term still holds (v0.17 review
/// fix): the pin resolves each into its owner before it drops the
/// term, so an enclosing query's makes that query an aggregate one
/// (`SELECT (SELECT 1 ORDER BY sum(t.a)) FROM t` is one row), though
/// nothing codes it (no misuse in a WHERE: inert, as an EXISTS
/// subquery's are). Pushes, as a term at this query's level, each
/// enclosing query's aggregate in `e` (inside a subquery too, its
/// level counted from here) and, with `own`, this query's own.
#[cfg(feature = "query")]
pub fn dropped_term_aggs(e: &RExpr, own: bool, out: &mut AVec<RExpr>) {
    visit_all_aggs(e, 0, &mut |a, d| {
        if let RExpr::Agg { lvl, .. } = a
            && (*lvl > d || (own && *lvl == d))
        {
            let mut c = a.clone();
            if let RExpr::Agg { lvl, marks, .. } = &mut c {
                marks.set(AggMarks::INERT, *lvl > d);
                *lvl = lvl.saturating_sub(d);
            }
            out.push(c);
        }
    });
}

/// Whether `e` holds an aggregate node satisfying `p` outside
/// any nested subquery (v0.16).
fn direct_agg(e: &RExpr, p: &dyn Fn(&RExpr) -> bool) -> bool {
    let f = |x: &RExpr| direct_agg(x, p);
    match e {
        RExpr::Agg { args, .. } => p(e) || args.iter().any(f),
        RExpr::SubScalar(_) | RExpr::SubExists(_) => false,
        RExpr::InSub(x, _, _) => f(x),
        RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_) => false,
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => f(a) || f(b),
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => f(a),
        RExpr::InList(x, l, ..) => f(x) || l.iter().any(f),
        RExpr::Between(x, a, b, _) => f(x) || f(a) || f(b),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            base.as_ref().is_some_and(|b| f(b))
                || whens.iter().any(|(w, t)| f(w) || f(t))
                || otherwise.as_ref().is_some_and(|o| f(o))
        }
        RExpr::Scalar(_, args) | RExpr::Win(_, args) => args.iter().any(f),
    }
}

/// Whether `e` holds an aggregate of an enclosing query inside a
/// nested subquery that this query owns (v0.16): its group
/// evaluation must substitute it before executing the subquery.
pub fn has_owned_sub_agg(e: &RExpr) -> bool {
    let mut any = false;
    visit_aggs(e, 0, &mut |_, d| any |= d > 0);
    any
}

/// How many aggregates of this query's sit in nested subqueries of
/// `e`, inert ones apart (`has_owned_sub_agg`).
#[cfg(feature = "window")]
pub fn owned_sub_aggs(e: &RExpr) -> usize {
    let mut n = 0;
    visit_aggs(e, 0, &mut |a, d| n += usize::from(d > 0 && !is_inert(a)));
    n
}

/// Whether an aggregate's arguments hold another aggregate of
/// the same query (v0.16; the pin's "misuse of aggregate
/// function": `sum(max(a))`, `sum((SELECT max(t.a) FROM u))`).
pub fn has_nested_agg(e: &RExpr) -> bool {
    let mut bad = false;
    visit_aggs(e, 0, &mut |a, d| {
        if let RExpr::Agg { args, .. } = a {
            for x in args.iter() {
                visit_aggs(x, d, &mut |n, _| bad |= !is_inert(n));
            }
        }
    });
    bad
}

/// Collect this query's aggregate nodes (for the min/max
/// bare-column rule), in `visit_aggs` order: its own, and
/// (v0.16) its aggregates inside nested subqueries — the pin
/// sets its min/max flag on the owning query.
pub fn collect_aggs<'x>(e: &'x RExpr, out: &mut AVec<&'x RExpr>) {
    visit_aggs(e, 0, &mut |a, _| out.push(a));
}

/// Replace every aggregate of the current query inside nested
/// subquery plans of `e` (depth >= 1, `visit_aggs`) by the
/// value `fold` gives it (v0.16): the owner's group evaluation,
/// before it executes those subqueries. Inert aggregates fold too
/// (v0.17: nothing reads their value, but the pin steps them in their
/// owner, so `SELECT EXISTS(SELECT sum(<overflow>)) FROM t` fails).
pub fn subst_owned_aggs<E>(
    e: &mut RExpr,
    d: u8,
    fold: &mut dyn FnMut(&RExpr) -> Result<OwnedValue, E>,
) -> Result<(), E> {
    // The walk is monomorphic (v0.17 size pass): `fold`'s error
    // waits here while the walk stops on the unit signal.
    let mut err = None;
    let _ = walk_aggs_mut(e, d, &mut |a, dd| {
        if let RExpr::Agg { lvl, .. } = a
            && *lvl == dd
            && dd > 0
        {
            match fold(a) {
                Ok(v) => *a = RExpr::Literal(v),
                Err(x) => {
                    err = Some(x);
                    return Err(());
                }
            }
            return Ok(true);
        }
        Ok(false)
    });
    match err {
        Some(x) => Err(x),
        None => Ok(()),
    }
}

/// Walk every node of `e` (at subquery depth `d`, + 1 per
/// nested plan as in `visit_aggs`), calling `f` on each
/// aggregate node first; `f` returning true means it replaced
/// the node, which is then not descended into (v0.16). `f`
/// returning `Err(())` stops the walk; a caller with an error to
/// report keeps it beside the closure, so the walk is compiled once
/// (v0.17 size pass).
pub(crate) fn walk_aggs_mut(
    e: &mut RExpr,
    d: u8,
    f: &mut dyn FnMut(&mut RExpr, u8) -> core::result::Result<bool, ()>,
) -> core::result::Result<(), ()> {
    let fold = f;
    // (The JSON functions and wrappers too: `jsub::place_in`.)
    #[cfg(feature = "json")]
    let hit = match e {
        RExpr::Agg { .. } | RExpr::Scalar(ScalarFn::Json(_), _) => true,
        #[cfg(feature = "functions")]
        RExpr::Scalar(ScalarFn::User(_), _) => true,
        _ => false,
    };
    #[cfg(not(feature = "json"))]
    let hit = matches!(e, RExpr::Agg { .. });
    if hit && fold(e, d)? {
        return Ok(());
    }
    match e {
        RExpr::SubScalar(p) | RExpr::SubExists(p) => {
            walk_plan_aggs_mut(p, d.saturating_add(1), fold)
        }
        RExpr::InSub(x, p, _) => {
            walk_aggs_mut(x, d, fold)?;
            walk_plan_aggs_mut(p, d.saturating_add(1), fold)
        }
        RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_) => Ok(()),
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => {
            walk_aggs_mut(a, d, fold)?;
            walk_aggs_mut(b, d, fold)
        }
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => walk_aggs_mut(a, d, fold),
        RExpr::InList(x, l, ..) => {
            walk_aggs_mut(x, d, fold)?;
            for i in l.as_mut_slice() {
                walk_aggs_mut(i, d, fold)?;
            }
            Ok(())
        }
        RExpr::Between(x, a, b, _) => {
            walk_aggs_mut(x, d, fold)?;
            walk_aggs_mut(a, d, fold)?;
            walk_aggs_mut(b, d, fold)
        }
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            if let Some(b) = base {
                walk_aggs_mut(b, d, fold)?;
            }
            for (w, t) in whens.as_mut_slice() {
                walk_aggs_mut(w, d, fold)?;
                walk_aggs_mut(t, d, fold)?;
            }
            if let Some(o) = otherwise {
                walk_aggs_mut(o, d, fold)?;
            }
            Ok(())
        }
        RExpr::Scalar(_, args) | RExpr::Agg { args, .. } | RExpr::Win(_, args) => {
            for a in args.as_mut_slice() {
                walk_aggs_mut(a, d, fold)?;
            }
            Ok(())
        }
    }
}

/// `walk_aggs_mut` over an access path's probes, bounds and the
/// other expressions it evaluates (v0.17 review fix), as
/// `remap_access` walks them.
#[cfg(feature = "expr_index")]
pub(crate) fn walk_access_aggs_mut(
    a: &mut crate::xplan::IdxAccess,
    d: u8,
    fold: &mut dyn FnMut(&mut RExpr, u8) -> core::result::Result<bool, ()>,
) -> core::result::Result<(), ()> {
    for p in a.eq.as_mut_slice() {
        for v in p.vals.as_mut_slice() {
            walk_aggs_mut(v, d, fold)?;
        }
        if let Some(s) = &mut p.sub {
            walk_aggs_mut(s, d, fold)?;
        }
    }
    for b in a.lo.iter_mut().chain(a.hi.iter_mut()) {
        walk_aggs_mut(&mut b.e, d, fold)?;
    }
    #[cfg(feature = "planner")]
    {
        if let Some(x) = &mut a.auto {
            for k in x.keys.as_mut_slice() {
                walk_aggs_mut(&mut k.val, d, fold)?;
            }
        }
        if let Some(o) = &mut a.or {
            for sub in o.subs.as_mut_slice() {
                walk_aggs_mut(&mut sub.cond, d, fold)?;
                if let Some(x) = &mut sub.acc {
                    walk_access_aggs_mut(x, d, fold)?;
                }
            }
        }
        if let Some(f) = &mut a.first {
            walk_aggs_mut(&mut f.0, d, fold)?;
        }
    }
    Ok(())
}

/// `walk_aggs_mut` over every expression of a plan (v0.16).
pub(crate) fn walk_plan_aggs_mut(
    p: &mut SubPlan,
    d: u8,
    fold: &mut dyn FnMut(&mut RExpr, u8) -> core::result::Result<bool, ()>,
) -> core::result::Result<(), ()> {
    for s in p.sources.as_mut_slice() {
        if let Some(on) = &mut s.on {
            walk_aggs_mut(on, d, fold)?;
        }
        if let Some(dp) = &mut s.derived {
            walk_plan_aggs_mut(dp, d, fold)?;
        }
        // (v0.17 review fix: an enclosing query's aggregate a nested
        // query uses as an index or rowid bound is substituted there
        // too; its access path kept the aggregate and failed with
        // `MisusedAggregate`.)
        #[cfg(feature = "expr_index")]
        if let Some(a) = &mut s.access {
            walk_access_aggs_mut(a, d, fold)?;
        }
        #[cfg(feature = "planner")]
        if let Some(a) = &mut s.unmatched {
            walk_access_aggs_mut(a, d, fold)?;
        }
        #[cfg(feature = "fts5")]
        if let Some(vt) = &mut s.vt {
            for (_, _, args, _) in vt.ors.as_mut_slice() {
                for a in args.as_mut_slice() {
                    walk_aggs_mut(a, d, fold)?;
                }
            }
        }
    }
    for e in p.items.as_mut_slice() {
        walk_aggs_mut(e, d, fold)?;
    }
    if let Some(e) = &mut p.filter {
        walk_aggs_mut(e, d, fold)?;
    }
    for e in p.group_by.as_mut_slice() {
        walk_aggs_mut(e, d, fold)?;
    }
    if let Some(e) = &mut p.having {
        walk_aggs_mut(e, d, fold)?;
    }
    for (e, _) in p.order_by.as_mut_slice() {
        walk_aggs_mut(e, d, fold)?;
    }
    for row in p.values.as_mut_slice() {
        for e in row.as_mut_slice() {
            walk_aggs_mut(e, d, fold)?;
        }
    }
    for (_, t) in p.compound.as_mut_slice() {
        walk_plan_aggs_mut(t, d, fold)?;
    }
    Ok(())
}

/// Whether a resolved expression contains a subquery node in
/// the *current* scope (v0.6). Subquery interiors are not
/// descended into: their nodes belong to the subquery's own
/// execution. An IN subquery's left operand is current-scope.
pub fn has_sub(e: &RExpr) -> bool {
    match e {
        RExpr::SubScalar(_) | RExpr::SubExists(_) | RExpr::InSub(..) => true,
        RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_) => false,
        RExpr::Binary(_, a, b) => has_sub(a) || has_sub(b),
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => has_sub(a),
        RExpr::InList(x, l, ..) => has_sub(x) || l.iter().any(has_sub),
        RExpr::Between(x, a, b, _) => has_sub(x) || has_sub(a) || has_sub(b),
        RExpr::Like(a, b, _) => has_sub(a) || has_sub(b),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            base.as_ref().is_some_and(|b| has_sub(b))
                || whens.iter().any(|(w, t)| has_sub(w) || has_sub(t))
                || otherwise.as_ref().is_some_and(|o| has_sub(o))
        }
        RExpr::Scalar(_, args) | RExpr::Win(_, args) => args.iter().any(has_sub),
        RExpr::Agg { args, .. } => args.iter().any(has_sub),
    }
}

/// Whether `e` holds a current-scope subquery that is correlated
/// (v0.16 review fix: the pin tests a WHERE term holding one after
/// the others, its `TERM_VARSELECT`).
pub fn has_corr_sub(e: &RExpr) -> bool {
    let f = has_corr_sub;
    match e {
        RExpr::SubScalar(p) | RExpr::SubExists(p) => !p.uncorrelated,
        RExpr::InSub(x, p, _) => !p.uncorrelated || f(x),
        RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_) => false,
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => f(a) || f(b),
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => f(a),
        RExpr::InList(x, l, ..) => f(x) || l.iter().any(f),
        RExpr::Between(x, a, b, _) => f(x) || f(a) || f(b),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            base.as_ref().is_some_and(|b| f(b))
                || whens.iter().any(|(w, t)| f(w) || f(t))
                || otherwise.as_ref().is_some_and(|o| f(o))
        }
        RExpr::Scalar(_, args) | RExpr::Win(_, args) | RExpr::Agg { args, .. } => {
            args.iter().any(f)
        }
    }
}

/// Collect the current-scope subquery nodes of `e` in
/// substitution traversal order (v0.6): children before the
/// node itself where a node has current-scope children (only
/// `InSub` does). `substitute` consumes values in exactly this
/// order.
/// The ids of the subquery plans in `e`, at any depth, whose FROM
/// clause (of any compound arm) names the table whose root page is
/// `root` directly (v0.16 review fix, `triggers` / `foreign_keys`):
/// the pin evaluates such a RETURNING subquery for every row, and
/// any other uncorrelated one once — even one that reads the table
/// through a nested subquery, a derived table, a view or a CTE
/// (probed). See `Statement::eval_returning`.
#[cfg(any(feature = "triggers", feature = "foreign_keys"))]
pub fn subs_reading(e: &RExpr, root: u32, out: &mut AVec<usize>) {
    let mut subs = AVec::new();
    collect_subs(e, &mut subs);
    for k in subs.iter() {
        let p = match k {
            SubKind::Scalar(p) | SubKind::Exists(p) | SubKind::In(_, p) => *p,
        };
        plan_subs_reading(p, root, out);
    }
}

/// `subs_reading` over one plan and the plans inside it.
#[cfg(any(feature = "triggers", feature = "foreign_keys"))]
pub(crate) fn plan_subs_reading(p: &SubPlan, root: u32, out: &mut AVec<usize>) {
    let mut direct = false;
    let mut cores: AVec<&SubPlan> = AVec::new();
    cores.push(p);
    for (_, c) in p.compound.iter() {
        cores.push(c);
    }
    for c in cores.iter() {
        for s in c.sources.iter() {
            match &s.derived {
                // (A virtual table has an empty derived plan.)
                #[cfg(feature = "vtab")]
                Some(_) if s.vt.is_some() => direct |= root == 0,
                Some(d) => plan_subs_reading(d, root, out),
                None if s.rec != 0 => {}
                // (Another database's table may have the same root.)
                #[cfg(feature = "attach")]
                None if s.ext != 0 => {}
                None => direct |= s.root == root,
            }
            if let Some(on) = &s.on {
                subs_reading(on, root, out);
            }
        }
        for e in c.items.iter().chain(c.group_by.iter()) {
            subs_reading(e, root, out);
        }
        for e in c.filter.iter().chain(c.having.iter()) {
            subs_reading(e, root, out);
        }
        for (e, _) in c.order_by.iter() {
            subs_reading(e, root, out);
        }
        for r in c.values.iter() {
            for e in r.iter() {
                subs_reading(e, root, out);
            }
        }
    }
    for e in p.limit.iter().chain(p.offset.iter()) {
        subs_reading(e, root, out);
    }
    if direct {
        out.push(p.id);
    }
}

pub fn collect_subs<'x>(e: &'x RExpr, out: &mut AVec<SubKind<'x>>) {
    match e {
        RExpr::SubScalar(p) => out.push(SubKind::Scalar(p)),
        RExpr::SubExists(p) => out.push(SubKind::Exists(p)),
        RExpr::InSub(x, p, _) => {
            collect_subs(x, out);
            out.push(SubKind::In(x, p));
        }
        RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_) => {}
        RExpr::Binary(_, a, b) => {
            collect_subs(a, out);
            collect_subs(b, out);
        }
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => collect_subs(a, out),
        RExpr::InList(x, l, ..) => {
            collect_subs(x, out);
            for i in l.iter() {
                collect_subs(i, out);
            }
        }
        RExpr::Between(x, a, b, _) => {
            collect_subs(x, out);
            collect_subs(a, out);
            collect_subs(b, out);
        }
        RExpr::Like(a, b, _) => {
            collect_subs(a, out);
            collect_subs(b, out);
        }
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            if let Some(b) = base {
                collect_subs(b, out);
            }
            for (w, t) in whens.iter() {
                collect_subs(w, out);
                collect_subs(t, out);
            }
            if let Some(o) = otherwise {
                collect_subs(o, out);
            }
        }
        RExpr::Scalar(_, args) | RExpr::Win(_, args) => {
            for a in args.iter() {
                collect_subs(a, out);
            }
        }
        RExpr::Agg { args, .. } => {
            for a in args.iter() {
                collect_subs(a, out);
            }
        }
    }
}

/// Rebuild `e` with every current-scope subquery node replaced
/// by its computed value (v0.6): scalar / EXISTS results become
/// literals, an IN subquery becomes an IN list of literals.
/// The left operand of an IN subquery after substitution
/// (v0.16): `sx` carrying the membership test's collation —
/// the binary rule between the left operand and the
/// subquery's result item (its rightmost core's, as on the
/// pin) — as an explicit `Collate`, since the IN list it
/// becomes compares by its left operand's collation alone.
fn in_sub_lhs(x: &RExpr, plan: &SubPlan, sx: RExpr) -> RExpr {
    let core = plan.compound.as_slice().last().map_or(plan, |(_, t)| t);
    let item = core.items.as_slice().first().or_else(|| {
        core.values
            .as_slice()
            .first()
            .and_then(|r| r.as_slice().first())
    });
    let coll = match item {
        Some(i) => binary_coll(x, i),
        None => expr_coll(x).unwrap_or_default(),
    };
    RExpr::Collate(Box::new(sx), coll, crate::record::Implicit::NO)
}

/// The collation `x IN (SELECT ...)` compares under (v0.16 review
/// fix, `expr_index`: an index probe's): the pin's binary-comparison
/// rule over `x` and the (rightmost core's) first result item, as
/// `in_sub_lhs` applies it.
#[cfg(feature = "expr_index")]
pub(crate) fn in_sub_coll(x: &RExpr, plan: &SubPlan) -> Coll {
    let core = plan.compound.as_slice().last().map_or(plan, |(_, t)| t);
    let item = core.items.as_slice().first().or_else(|| {
        core.values
            .as_slice()
            .first()
            .and_then(|r| r.as_slice().first())
    });
    match item {
        Some(i) => binary_coll(x, i),
        None => expr_coll(x).unwrap_or_default(),
    }
}

/// An IN subquery node after substitution: an `InList` (marked
/// as substituted) of the subquery's values, with the left
/// operand `sx` (the substituted `x`) carrying the membership
/// collation (`in_sub_lhs`). A row-value left operand (v0.16,
/// `sql`) gets one collation per element and the row-major
/// values regrouped into rows of its size, each element
/// carrying its result column's affinity.
fn in_sub_list(x: &RExpr, plan: &SubPlan, sx: RExpr, value: &SubValue, neg: bool) -> RExpr {
    if let SubValue::Fail(k) = value {
        return RExpr::Raise(*k);
    }
    let wrap = |v: &OwnedValue, aff: Option<Affinity>| match aff {
        Some(a) => RExpr::AffLiteral(v.clone(), Some(a), None),
        None => RExpr::Literal(v.clone()),
    };
    #[cfg(feature = "sql")]
    if let (RExpr::Scalar(ScalarFn::Vector, xs), RExpr::Scalar(ScalarFn::Vector, sxs)) = (x, &sx) {
        let core = plan.compound.as_slice().last().map_or(plan, |(_, t)| t);
        let n = xs.len().max(1);
        let mut lhs = AVec::new();
        let mut affs = AVec::new();
        for (j, (xe, se)) in xs.iter().zip(sxs.iter()).enumerate() {
            let item = core.items.as_slice().get(j).or_else(|| {
                core.values
                    .as_slice()
                    .first()
                    .and_then(|r| r.as_slice().get(j))
            });
            let coll = match item {
                Some(i) => binary_coll(xe, i),
                None => expr_coll(xe).unwrap_or_default(),
            };
            lhs.push(RExpr::Collate(
                Box::new(se.clone()),
                coll,
                crate::record::Implicit::NO,
            ));
            affs.push(sub_col_affinity(plan, j));
        }
        let vals: &[OwnedValue] = match value {
            SubValue::Many(vs, _) => vs.as_slice(),
            SubValue::One(..) | SubValue::Fail(_) => &[],
        };
        let mut rows = AVec::new();
        for chunk in vals.chunks(n) {
            let mut row = AVec::new();
            for (j, v) in chunk.iter().enumerate() {
                row.push(wrap(v, affs.as_slice().get(j).copied().flatten()));
            }
            rows.push(RExpr::Scalar(ScalarFn::Vector, row));
        }
        return RExpr::InList(
            Box::new(RExpr::Scalar(ScalarFn::Vector, lhs)),
            rows.into(),
            neg,
            true,
        );
    }
    let sx = in_sub_lhs(x, plan, sx);
    let mut list = AVec::new();
    match value {
        SubValue::Many(vs, aff) => {
            for v in vs.iter() {
                list.push(wrap(v, *aff));
            }
        }
        SubValue::One(v, aff) => list.push(wrap(v, *aff)),
        SubValue::Fail(_) => {}
    }
    RExpr::InList(Box::new(sx), list.into(), neg, true)
}

/// `substitute`, boxed.
#[inline(never)]
fn substitute_box(e: &RExpr, values: &[SubValue], pos: &mut usize) -> Box<RExpr> {
    Box::new(substitute(e, values, pos))
}

/// `values` is consumed in `collect_subs` order; the caller
/// guarantees the counts match.
pub fn substitute(e: &RExpr, values: &[SubValue], pos: &mut usize) -> RExpr {
    match e {
        RExpr::SubScalar(_) | RExpr::SubExists(_) => {
            let v = match &values[*pos] {
                SubValue::One(v, aff) => match aff {
                    Some(a) => RExpr::AffLiteral(v.clone(), Some(*a), None),
                    None => RExpr::Literal(v.clone()),
                },
                SubValue::Many(_, _) => RExpr::Literal(OwnedValue::Null),
                SubValue::Fail(k) => RExpr::Raise(*k),
            };
            *pos += 1;
            v
        }
        RExpr::InSub(x, plan, neg) => {
            let sx = substitute(x, values, pos);
            let v = &values[*pos];
            *pos += 1;
            in_sub_list(x, plan, sx, v, *neg)
        }
        RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_) => e.clone(),
        RExpr::Binary(op, a, b) => RExpr::Binary(
            *op,
            substitute_box(a, values, pos),
            substitute_box(b, values, pos),
        ),
        RExpr::Neg(a) => RExpr::Neg(substitute_box(a, values, pos)),
        RExpr::Pos(a) => RExpr::Pos(substitute_box(a, values, pos)),
        RExpr::Not(a) => RExpr::Not(substitute_box(a, values, pos)),
        RExpr::IsNull(a, neg) => RExpr::IsNull(substitute_box(a, values, pos), *neg),
        RExpr::InList(x, l, neg, sub) => {
            let sx = substitute(x, values, pos);
            let mut out = AVec::new();
            for i in l.iter() {
                out.push(substitute(i, values, pos));
            }
            RExpr::InList(Box::new(sx), out.into(), *neg, *sub)
        }
        RExpr::Between(x, a, b, neg) => RExpr::Between(
            substitute_box(x, values, pos),
            substitute_box(a, values, pos),
            substitute_box(b, values, pos),
            *neg,
        ),
        RExpr::Like(a, b, neg) => RExpr::Like(
            substitute_box(a, values, pos),
            substitute_box(b, values, pos),
            *neg,
        ),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            let sbase = base.as_ref().map(|b| substitute_box(b, values, pos));
            let mut ws = AVec::new();
            for (w, t) in whens.iter() {
                ws.push((substitute(w, values, pos), substitute(t, values, pos)));
            }
            let sother = otherwise.as_ref().map(|o| substitute_box(o, values, pos));
            RExpr::Case {
                base: sbase,
                whens: ws,
                otherwise: sother,
            }
        }
        #[cfg(feature = "window")]
        RExpr::Win(c, args) => {
            let mut out = AVec::new();
            for a in args.iter() {
                out.push(substitute(a, values, pos));
            }
            RExpr::Win(c.clone(), out)
        }
        #[cfg(not(feature = "window"))]
        RExpr::Win(c, _) => match *c {},
        RExpr::Scalar(f, args) => {
            let mut out = AVec::new();
            for a in args.iter() {
                out.push(substitute(a, values, pos));
            }
            RExpr::Scalar(*f, out)
        }
        RExpr::Cast(a, aff) => RExpr::Cast(substitute_box(a, values, pos), *aff),
        RExpr::Collate(a, c, i) => RExpr::Collate(substitute_box(a, values, pos), *c, *i),
        RExpr::Agg {
            kind,
            marks,
            args,
            lvl,
            #[cfg(feature = "sql")]
            ext,
            #[cfg(feature = "sql")]
            end,
        } => {
            let mut out = AVec::new();
            for a in args.iter() {
                out.push(substitute(a, values, pos));
            }
            RExpr::Agg {
                kind: *kind,
                marks: *marks,
                args: out,
                lvl: *lvl,
                #[cfg(feature = "sql")]
                ext: ext.clone(),
                #[cfg(feature = "sql")]
                end: *end,
            }
        }
    }
}

/// Whether a subquery node occurs inside an aggregate's
/// arguments: such subqueries need per-group-row execution
/// (v0.11, behind the `sql` feature). Without that feature the
/// planners refuse them at plan time with
/// `Error::Unsupported` rather than mis-evaluating.
pub fn sub_in_agg_args(e: &RExpr) -> bool {
    match e {
        RExpr::Agg { args, .. } => args.iter().any(has_sub),
        RExpr::SubScalar(_) | RExpr::SubExists(_) => false,
        RExpr::InSub(x, _, _) => sub_in_agg_args(x),
        RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_) => false,
        RExpr::Binary(_, a, b) => sub_in_agg_args(a) || sub_in_agg_args(b),
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => sub_in_agg_args(a),
        RExpr::InList(x, l, ..) => sub_in_agg_args(x) || l.iter().any(sub_in_agg_args),
        RExpr::Between(x, a, b, _) => {
            sub_in_agg_args(x) || sub_in_agg_args(a) || sub_in_agg_args(b)
        }
        RExpr::Like(a, b, _) => sub_in_agg_args(a) || sub_in_agg_args(b),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            base.as_ref().is_some_and(|b| sub_in_agg_args(b))
                || whens
                    .iter()
                    .any(|(w, t)| sub_in_agg_args(w) || sub_in_agg_args(t))
                || otherwise.as_ref().is_some_and(|o| sub_in_agg_args(o))
        }
        RExpr::Scalar(_, args) | RExpr::Win(_, args) => args.iter().any(sub_in_agg_args),
    }
}

/// Collect the *outermost* aggregate nodes of `e` (v0.11),
/// in the traversal order `substitute_group` consumes them:
/// like `collect_aggs`, but an aggregate's own arguments are
/// not descended into (a nested aggregate there is a misuse
/// the evaluator refuses, not a second fold). Subquery
/// interiors are a separate grouping scope, as in
/// `collect_aggs`.
pub fn collect_outer_aggs<'x>(e: &'x RExpr, out: &mut AVec<&'x RExpr>) {
    match e {
        RExpr::SubScalar(_) | RExpr::SubExists(_) => {}
        RExpr::InSub(x, _, _) => collect_outer_aggs(x, out),
        RExpr::Agg { .. } => out.push(e),
        RExpr::Binary(_, a, b) => {
            collect_outer_aggs(a, out);
            collect_outer_aggs(b, out);
        }
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => collect_outer_aggs(a, out),
        RExpr::InList(x, l, ..) => {
            collect_outer_aggs(x, out);
            for i in l.iter() {
                collect_outer_aggs(i, out);
            }
        }
        RExpr::Between(x, a, b, _) => {
            collect_outer_aggs(x, out);
            collect_outer_aggs(a, out);
            collect_outer_aggs(b, out);
        }
        RExpr::Like(a, b, _) => {
            collect_outer_aggs(a, out);
            collect_outer_aggs(b, out);
        }
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            if let Some(b) = base {
                collect_outer_aggs(b, out);
            }
            for (w, t) in whens.iter() {
                collect_outer_aggs(w, out);
                collect_outer_aggs(t, out);
            }
            if let Some(o) = otherwise {
                collect_outer_aggs(o, out);
            }
        }
        RExpr::Scalar(_, args) => {
            for a in args.iter() {
                collect_outer_aggs(a, out);
            }
        }
        _ => {}
    }
}

/// Collect the current-scope subquery nodes of `e` that lie
/// OUTSIDE any aggregate's arguments (v0.11), in the order
/// `substitute_group` consumes them. Aggregate interiors are
/// skipped entirely: their subqueries are computed per group
/// row by the executor, never against the representative row.
pub fn collect_subs_outside_agg<'x>(e: &'x RExpr, out: &mut AVec<SubKind<'x>>) {
    match e {
        RExpr::SubScalar(p) => out.push(SubKind::Scalar(p)),
        RExpr::SubExists(p) => out.push(SubKind::Exists(p)),
        RExpr::InSub(x, p, _) => {
            collect_subs_outside_agg(x, out);
            out.push(SubKind::In(x, p));
        }
        RExpr::Agg { .. }
        | RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_) => {}
        RExpr::Binary(_, a, b) => {
            collect_subs_outside_agg(a, out);
            collect_subs_outside_agg(b, out);
        }
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => collect_subs_outside_agg(a, out),
        RExpr::InList(x, l, ..) => {
            collect_subs_outside_agg(x, out);
            for i in l.iter() {
                collect_subs_outside_agg(i, out);
            }
        }
        RExpr::Between(x, a, b, _) => {
            collect_subs_outside_agg(x, out);
            collect_subs_outside_agg(a, out);
            collect_subs_outside_agg(b, out);
        }
        RExpr::Like(a, b, _) => {
            collect_subs_outside_agg(a, out);
            collect_subs_outside_agg(b, out);
        }
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            if let Some(b) = base {
                collect_subs_outside_agg(b, out);
            }
            for (w, t) in whens.iter() {
                collect_subs_outside_agg(w, out);
                collect_subs_outside_agg(t, out);
            }
            if let Some(o) = otherwise {
                collect_subs_outside_agg(o, out);
            }
        }
        RExpr::Scalar(_, args) | RExpr::Win(_, args) => {
            for a in args.iter() {
                collect_subs_outside_agg(a, out);
            }
        }
    }
}

/// Rebuild a group expression for synchronous evaluation
/// (v0.11): every outermost aggregate node is replaced by the
/// literal of its already-computed fold (consumed from
/// `agg_values` in `collect_outer_aggs` order), and every
/// subquery node outside an aggregate's arguments is replaced
/// by its representative-row value (consumed from `values` in
/// `collect_subs_outside_agg` order). Subqueries INSIDE an
/// aggregate were folded into that aggregate's value per
/// group row by the executor, so nothing of them remains.
/// The result contains no aggregate and no subquery node, so
/// bare columns read the representative row exactly as in a
/// plain group evaluation.
pub fn substitute_group(
    e: &RExpr,
    values: &[SubValue],
    pos: &mut usize,
    agg_values: &[OwnedValue],
    agg_pos: &mut usize,
) -> RExpr {
    match e {
        RExpr::Agg { .. } => {
            let v = agg_values[*agg_pos].clone();
            *agg_pos += 1;
            RExpr::Literal(v)
        }
        RExpr::SubScalar(_) | RExpr::SubExists(_) => {
            let v = match &values[*pos] {
                SubValue::One(v, aff) => match aff {
                    Some(a) => RExpr::AffLiteral(v.clone(), Some(*a), None),
                    None => RExpr::Literal(v.clone()),
                },
                SubValue::Many(_, _) => RExpr::Literal(OwnedValue::Null),
                SubValue::Fail(k) => RExpr::Raise(*k),
            };
            *pos += 1;
            v
        }
        RExpr::InSub(x, plan, neg) => {
            let sx = substitute_group(x, values, pos, agg_values, agg_pos);
            let v = &values[*pos];
            *pos += 1;
            in_sub_list(x, plan, sx, v, *neg)
        }
        RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_) => e.clone(),
        RExpr::Binary(op, a, b) => RExpr::Binary(
            *op,
            Box::new(substitute_group(a, values, pos, agg_values, agg_pos)),
            Box::new(substitute_group(b, values, pos, agg_values, agg_pos)),
        ),
        RExpr::Neg(a) => RExpr::Neg(Box::new(substitute_group(
            a, values, pos, agg_values, agg_pos,
        ))),
        RExpr::Pos(a) => RExpr::Pos(Box::new(substitute_group(
            a, values, pos, agg_values, agg_pos,
        ))),
        RExpr::Not(a) => RExpr::Not(Box::new(substitute_group(
            a, values, pos, agg_values, agg_pos,
        ))),
        RExpr::IsNull(a, neg) => RExpr::IsNull(
            Box::new(substitute_group(a, values, pos, agg_values, agg_pos)),
            *neg,
        ),
        RExpr::InList(x, l, neg, sub) => {
            let sx = substitute_group(x, values, pos, agg_values, agg_pos);
            let mut out = AVec::new();
            for i in l.iter() {
                out.push(substitute_group(i, values, pos, agg_values, agg_pos));
            }
            RExpr::InList(Box::new(sx), out.into(), *neg, *sub)
        }
        RExpr::Between(x, a, b, neg) => RExpr::Between(
            Box::new(substitute_group(x, values, pos, agg_values, agg_pos)),
            Box::new(substitute_group(a, values, pos, agg_values, agg_pos)),
            Box::new(substitute_group(b, values, pos, agg_values, agg_pos)),
            *neg,
        ),
        RExpr::Like(a, b, neg) => RExpr::Like(
            Box::new(substitute_group(a, values, pos, agg_values, agg_pos)),
            Box::new(substitute_group(b, values, pos, agg_values, agg_pos)),
            *neg,
        ),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            let sbase = base
                .as_ref()
                .map(|b| Box::new(substitute_group(b, values, pos, agg_values, agg_pos)));
            let mut ws = AVec::new();
            for (w, t) in whens.iter() {
                ws.push((
                    substitute_group(w, values, pos, agg_values, agg_pos),
                    substitute_group(t, values, pos, agg_values, agg_pos),
                ));
            }
            let sother = otherwise
                .as_ref()
                .map(|o| Box::new(substitute_group(o, values, pos, agg_values, agg_pos)));
            RExpr::Case {
                base: sbase,
                whens: ws,
                otherwise: sother,
            }
        }
        #[cfg(feature = "window")]
        RExpr::Win(c, args) => {
            let mut out = AVec::new();
            for a in args.iter() {
                out.push(substitute_group(a, values, pos, agg_values, agg_pos));
            }
            RExpr::Win(c.clone(), out)
        }
        #[cfg(not(feature = "window"))]
        RExpr::Win(c, _) => match *c {},
        RExpr::Scalar(f, args) => {
            let mut out = AVec::new();
            for a in args.iter() {
                out.push(substitute_group(a, values, pos, agg_values, agg_pos));
            }
            RExpr::Scalar(*f, out)
        }
        RExpr::Cast(a, aff) => RExpr::Cast(
            Box::new(substitute_group(a, values, pos, agg_values, agg_pos)),
            *aff,
        ),
        RExpr::Collate(a, c, i) => RExpr::Collate(
            Box::new(substitute_group(a, values, pos, agg_values, agg_pos)),
            *c,
            *i,
        ),
    }
}

// ---------------- value coercion ----------------

/// A numeric view of a value (SQLite arithmetic conversion).
#[derive(Debug, Clone, Copy)]
pub enum Num {
    Int(i64),
    Real(f64),
}

impl Num {
    // Size: one copy on a microcontroller, inlined on a host.
    #[cfg_attr(target_os = "none", inline(never))]
    pub fn as_f64(&self) -> f64 {
        match self {
            Num::Int(i) => *i as f64,
            Num::Real(r) => *r,
        }
    }
}

/// Parse the longest numeric prefix of `t` (SQLite's text→number
/// conversion for CAST and arithmetic): leading spaces skipped,
/// optional sign, digits with optional fraction/exponent. Returns
/// None when the prefix has no digits at all.
///
/// Like the pin's `sqlite3AtoF`, this reads bytes: what follows the
/// prefix is never looked at (`x'38ff' + 0` is 8 — it used to be 0
/// because the whole buffer had to be UTF-8), and only the ASCII
/// spaces `sqlite3Isspace` knows are skipped (v0.16 fix, ungated).
pub fn parse_num_prefix(b: &[u8]) -> Option<Num> {
    let mut i = 0usize;
    while i < b.len() && matches!(b[i], b' ' | b'\t'..=b'\r') {
        i += 1;
    }
    let start = i;
    if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
        i += 1;
    }
    let mut digits = 0usize;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    let mut is_real = false;
    if i < b.len() && b[i] == b'.' {
        is_real = true;
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return None;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'-' || b[j] == b'+') {
            j += 1;
        }
        let exp_start = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > exp_start {
            is_real = true;
            i = j;
        }
    }
    // Sign, digits, '.' and exponent only: always ASCII.
    let text = core::str::from_utf8(b.get(start..i)?).ok()?;
    if !is_real {
        if let Ok(v) = text.parse::<i64>() {
            return Some(Num::Int(v));
        }
        // Integer literal too large for i64: SQLite saturates for
        // CAST, and yields a real for arithmetic. Use real here;
        // the CAST-to-integer path clamps separately.
        return crate::sql::lexer::parse_real_signed(text.as_bytes()).map(Num::Real);
    }
    crate::sql::lexer::parse_real_signed(text.as_bytes()).map(Num::Real)
}

/// The number a value converts to for arithmetic: NULL stays NULL
/// (the caller checks), non-numeric text/blob convert to 0.
pub fn to_number(v: &OwnedValue) -> Option<Num> {
    match v {
        OwnedValue::Null => None,
        OwnedValue::Integer(i) => Some(Num::Int(*i)),
        OwnedValue::Real(r) => Some(Num::Real(*r)),
        OwnedValue::Text(t) | OwnedValue::Blob(t) => {
            let n = parse_num_prefix(t.as_slice()).unwrap_or(Num::Int(0));
            // `computeNumericType`: an integer that ends at a NUL is a
            // whole number to `sqlite3AtoF`, not to `sqlite3Atoi64`,
            // so it is a REAL (`x'3500' + 0` is 5.0).
            match n {
                Num::Int(i)
                    if t.as_slice().contains(&0)
                        && crate::record::text_to_number(t.as_slice()).is_some() =>
                {
                    Some(Num::Real(i as f64))
                }
                n => Some(n),
            }
        }
    }
}

/// The pin's `sqlite3Atoi64` over text (v0.16): ASCII spaces,
/// an optional sign, then the leading digits only — a `.` or an
/// exponent ends the number (`'1e18'` is 1) — saturating at the
/// i64 bounds. What the pin's `sqlite3VdbeIntValue` reads from
/// a TEXT or BLOB: CAST(x AS INTEGER) and `%` operands.
pub fn atoi_prefix(t: &[u8]) -> i64 {
    let mut i = 0usize;
    while t
        .get(i)
        .is_some_and(|c| matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r'))
    {
        i += 1;
    }
    let neg = t.get(i) == Some(&b'-');
    if matches!(t.get(i), Some(b'-' | b'+')) {
        i += 1;
    }
    // Accumulate the magnitude as a negative number, which holds
    // i64::MIN exactly; saturate on overflow.
    let mut v: i64 = 0;
    let mut over = false;
    while let Some(d) = t.get(i).filter(|c| c.is_ascii_digit()) {
        match v
            .checked_mul(10)
            .and_then(|x| x.checked_sub(i64::from(d - b'0')))
        {
            Some(x) => v = x,
            None => over = true,
        }
        i += 1;
    }
    match (neg, over) {
        (true, true) => i64::MIN,
        (false, true) => i64::MAX,
        (true, false) => v,
        (false, false) => v.checked_neg().unwrap_or(i64::MAX),
    }
}

/// The integer the pin's `sqlite3VdbeIntValue` reads from a
/// value (v0.16): reals truncate and clamp, text and blobs take
/// their integer prefix (`atoi_prefix`).
pub(crate) fn int_value(v: &OwnedValue) -> i64 {
    match v {
        OwnedValue::Null => 0,
        OwnedValue::Integer(i) => *i,
        OwnedValue::Real(r) => num_to_i64(Num::Real(*r)),
        OwnedValue::Text(t) | OwnedValue::Blob(t) => atoi_prefix(t.as_slice()),
    }
}

/// `round(r, n)` as the pin computes it (v0.16), for `n` in
/// 0..=30: a value beyond ±2^52 has no fraction and stays; with
/// `n` 0 it is `(double)(i64)(r ± 0.5)`; otherwise the pin prints
/// `%!.*f` from its own digits and reads the text back
/// (`record::round_digits`).
fn round_real(r: f64, n: i64) -> f64 {
    const LIM: f64 = 4_503_599_627_370_496.0;
    if r.is_nan() || !(-LIM..=LIM).contains(&r) {
        return r;
    }
    if n <= 0 {
        return (if r < 0.0 { r - 0.5 } else { r + 0.5 }) as i64 as f64;
    }
    crate::record::round_digits(r, n)
}

/// Truncating conversion to i64 with SQLite's clamping at the
/// i64 bounds (CAST semantics for out-of-range reals).
pub fn num_to_i64(n: Num) -> i64 {
    match n {
        Num::Int(i) => i,
        Num::Real(r) => {
            const TWO_63: f64 = 9_223_372_036_854_775_808.0;
            if r.is_nan() {
                0
            } else if r >= TWO_63 {
                i64::MAX
            } else if r < -TWO_63 {
                i64::MIN
            } else {
                r as i64
            }
        }
    }
}

/// Render a value as text (SQLite's text conversion): used by
/// `||`, group_concat, and the text-valued scalar functions.
pub fn to_text(v: &OwnedValue) -> Option<AVec<u8>> {
    match v {
        OwnedValue::Null => None,
        OwnedValue::Integer(i) => {
            let mut t = AVec::new();
            render_int(*i, &mut t);
            Some(t)
        }
        OwnedValue::Real(r) => {
            let mut t = AVec::new();
            render_real(*r, &mut t);
            Some(t)
        }
        OwnedValue::Text(t) => Some(t.clone()),
        OwnedValue::Blob(t) => Some(t.clone()),
    }
}

/// Three-valued truth: None is NULL (unknown).
pub fn truthy(v: &OwnedValue) -> Option<bool> {
    match v {
        OwnedValue::Null => None,
        OwnedValue::Integer(i) => Some(*i != 0),
        OwnedValue::Real(r) => Some(*r != 0.0),
        OwnedValue::Text(t) | OwnedValue::Blob(t) => match parse_num_prefix(t.as_slice()) {
            Some(Num::Int(i)) => Some(i != 0),
            Some(Num::Real(r)) => Some(r != 0.0),
            None => Some(false),
        },
    }
}

fn bool_val(b: bool) -> OwnedValue {
    OwnedValue::Integer(if b { 1 } else { 0 })
}

/// `CAST(x AS <affinity type>)` — SQLite's dedicated conversion
/// rules (prefix parses for text, clamping for reals), which
/// differ from INSERT affinity's whole-string rule.
pub fn cast_value(v: &OwnedValue, aff: Affinity) -> OwnedValue {
    match aff {
        // (No CAST names it.)
        #[cfg(feature = "sql")]
        Affinity::None => v.clone(),
        Affinity::Blob => match v {
            OwnedValue::Text(t) => OwnedValue::Blob(t.clone()),
            OwnedValue::Integer(_) | OwnedValue::Real(_) => match to_text(v) {
                Some(t) => OwnedValue::Blob(t),
                None => OwnedValue::Null,
            },
            other => other.clone(),
        },
        Affinity::Text => match v {
            OwnedValue::Blob(t) => OwnedValue::Text(t.clone()),
            OwnedValue::Integer(_) | OwnedValue::Real(_) => match to_text(v) {
                Some(t) => OwnedValue::Text(t),
                None => OwnedValue::Null,
            },
            other => other.clone(),
        },
        Affinity::Integer => match v {
            OwnedValue::Null => OwnedValue::Null,
            OwnedValue::Integer(i) => OwnedValue::Integer(*i),
            OwnedValue::Real(r) => OwnedValue::Integer(num_to_i64(Num::Real(*r))),
            // v0.16 fix: the integer prefix only, as the pin's
            // `sqlite3Atoi64` (CAST('1e18' AS INTEGER) is 1).
            OwnedValue::Text(t) | OwnedValue::Blob(t) => {
                OwnedValue::Integer(atoi_prefix(t.as_slice()))
            }
        },
        Affinity::Real => match v {
            OwnedValue::Null => OwnedValue::Null,
            OwnedValue::Integer(i) => OwnedValue::Real(*i as f64),
            OwnedValue::Real(r) => OwnedValue::Real(*r),
            OwnedValue::Text(t) | OwnedValue::Blob(t) => {
                OwnedValue::Real(match parse_num_prefix(t.as_slice()) {
                    Some(n) => n.as_f64(),
                    None => 0.0,
                })
            }
        },
        Affinity::Numeric => match v {
            OwnedValue::Null => OwnedValue::Null,
            OwnedValue::Integer(_) | OwnedValue::Real(_) => v.clone(),
            // The pin's `sqlite3VdbeMemNumerify` (v0.16 fix): an
            // integer-shaped prefix that fits i64 is that
            // INTEGER; any other number is an INTEGER only when it
            // is integral and |x| < 2^51 (`sqlite3RealSameAsInt`),
            // else a REAL — CAST('9223372036854775808' AS NUMERIC)
            // and CAST('1e18' AS NUMERIC) are REALs.
            OwnedValue::Text(t) | OwnedValue::Blob(t) => match parse_num_prefix(t.as_slice()) {
                Some(Num::Int(i)) => OwnedValue::Integer(i),
                Some(Num::Real(r)) => {
                    const TWO_51: f64 = 2_251_799_813_685_248.0;
                    let i = num_to_i64(Num::Real(r));
                    if (-TWO_51..TWO_51).contains(&r) && (i as f64) == r {
                        OwnedValue::Integer(i)
                    } else {
                        OwnedValue::Real(r)
                    }
                }
                None => OwnedValue::Integer(0),
            },
        },
    }
}

// ---------------- evaluation ----------------

/// Connection state the evaluator reads (v0.16, `sql`): the
/// pin's `last_insert_rowid()`, `changes()`, `total_changes()`
/// and the random stream behind `random()` / `randomblob()`. One
/// per connection; the cells are updated from `&self` paths (a
/// statement's writes, the random draws), never through global
/// state. Without `sql` it is empty.
#[derive(Debug)]
pub struct Env {
    /// The connection's last-error notes (v0.17, #54, `sql`;
    /// `crate::error::Notes`): shared with its TEMP and attached
    /// databases' connections, whose errors surface as its own.
    #[cfg(feature = "sql")]
    pub(crate) notes: alloc::rc::Rc<crate::error::Notes>,
    /// The flag pragmas of leaf `pragma_settings`
    /// (`session::settings::Flag` bits): one set per connection,
    /// shared with its TEMP and attached databases' connections.
    #[cfg(feature = "pragma_settings")]
    pub(crate) flags: alloc::rc::Rc<core::cell::Cell<u32>>,
    #[cfg(feature = "sql")]
    pub last_rowid: core::cell::Cell<i64>,
    /// A statement counted its changes (`finish`) since this was
    /// cleared.
    #[cfg(all(feature = "vtab_db", feature = "fts5"))]
    pub counted: core::cell::Cell<bool>,
    #[cfg(feature = "sql")]
    pub changes: core::cell::Cell<i64>,
    #[cfg(feature = "sql")]
    pub total_changes: core::cell::Cell<i64>,
    #[cfg(feature = "sql")]
    pub prng: crate::func::Prng,
    /// Rows the running INSERT / UPDATE / DELETE has changed so
    /// far (moved to `changes` when it succeeds).
    #[cfg(feature = "sql")]
    pub pending: core::cell::Cell<i64>,
    /// `PRAGMA case_sensitive_like` (v0.16): LIKE and `like()`
    /// compare ASCII letters case-sensitively while set.
    #[cfg(feature = "sql")]
    pub case_like: core::cell::Cell<bool>,
    /// The message of the last `RAISE(...)` evaluated (v0.16,
    /// `triggers`; `Connection::raise_message`).
    #[cfg(feature = "triggers")]
    pub raise_msg: core::cell::RefCell<AVec<u8>>,
    /// The documents of the `json_each` / `json_tree` calls the
    /// running statement has made (v0.16, `json`): their rows hold
    /// handles into these, decoded when a column is read, so a row
    /// costs its own few bytes, not the document
    /// (`json::TvfDocs`). `Statement::step` drops the ones it added
    /// when it returns.
    #[cfg(feature = "json")]
    pub json_docs: crate::json::TvfDocs,
    /// The rows the running statement's full-text queries returned
    /// (v0.16, `fts5`): a full-text table's hidden column holds a
    /// handle into these, which `bm25()` / `highlight()` /
    /// `snippet()` read. `Statement::step` drops the ones it added.
    #[cfg(feature = "fts5")]
    pub fts_rows: crate::fts5::aux::AuxRows,
    /// What marks this connection's `fts5_locale()` values.
    #[cfg(feature = "fts5_options")]
    pub locale_hdr: crate::fts5::config::LocaleHdr,
    /// The database's text encoding (v0.16, `utf16`): what the
    /// BINARY collation, hex(), CAST(... AS BLOB) and blob-to-text
    /// conversions see (`crate::utf16`).
    #[cfg(feature = "utf16")]
    pub enc: core::cell::Cell<crate::record::TextEnc>,
    /// The running statement's instant (v0.16, `datetime`): a
    /// Julian day in milliseconds, read from `clock` on the first
    /// need and kept until the next top-level statement execution
    /// (the pin's `sqlite3StmtCurrentTime`).
    #[cfg(feature = "datetime")]
    pub now: core::cell::Cell<Option<i64>>,
    /// The statement whose instant `now` holds (v0.16, `datetime`;
    /// `claim_clock`), and the last claim handed out.
    #[cfg(feature = "datetime")]
    pub now_owner: core::cell::Cell<u64>,
    #[cfg(feature = "datetime")]
    pub now_seq: core::cell::Cell<u64>,
    /// The wall clock (`Config::clock`; v0.16, `datetime`).
    #[cfg(feature = "datetime")]
    pub clock: Option<fn() -> i64>,
    /// The time-zone hook (`Config::tz_offset`; v0.16, `datetime`):
    /// `None` is UTC.
    #[cfg(feature = "datetime")]
    pub tz: Option<crate::datetime::TzOffset>,
}

/// Where an evaluation finds the application-defined functions it
/// calls (`functions`): the connection's registry. Nothing without the
/// feature.
#[derive(Clone, Copy, Default)]
pub struct Calls<'x> {
    #[cfg(feature = "functions")]
    pub(crate) notes: Option<&'x crate::error::Notes>,
    _life: core::marker::PhantomData<&'x ()>,
}

impl Calls<'_> {
    /// No connection's: any such call is refused.
    pub const NONE: Calls<'static> = Calls {
        #[cfg(feature = "functions")]
        notes: None,
        _life: core::marker::PhantomData,
    };
}

#[cfg(feature = "functions")]
impl<'x> Calls<'x> {
    pub(crate) fn of(notes: &'x crate::error::Notes) -> Calls<'x> {
        Calls {
            notes: Some(notes),
            ..Calls::NONE
        }
    }
}

impl Env {
    /// The connection's application-defined functions.
    #[inline]
    #[cfg_attr(not(feature = "functions"), allow(clippy::unused_self))]
    pub fn calls(&self) -> Calls<'_> {
        #[cfg(feature = "functions")]
        return Calls::of(&self.notes);
        #[cfg(not(feature = "functions"))]
        Calls::NONE
    }

    /// Whether a call of `f` with two arguments is `x MATCH q`, which a
    /// full-text table's xBestIndex takes: the built-in placeholder,
    /// or a function the application named `match`.
    #[cfg(feature = "fts5")]
    #[inline]
    #[cfg_attr(not(feature = "functions"), allow(clippy::unused_self))]
    pub fn is_match(&self, f: ScalarFn) -> bool {
        #[cfg(feature = "functions")]
        if let ScalarFn::User(u) = f {
            return eq_ci(self.notes.functions.name(u).as_slice(), b"match");
        }
        f == ScalarFn::Match
    }

    /// A fresh connection's state: no rows inserted or changed,
    /// the random stream seeded from `seed` (`Config::nonce_seed`).
    pub fn new(seed: u64) -> Env {
        let _ = seed;
        Env {
            #[cfg(feature = "sql")]
            notes: alloc::rc::Rc::default(),
            #[cfg(feature = "pragma_settings")]
            flags: alloc::rc::Rc::new(core::cell::Cell::new(
                crate::session::settings::DEFAULT_FLAGS,
            )),
            #[cfg(feature = "sql")]
            last_rowid: core::cell::Cell::new(0),
            #[cfg(all(feature = "vtab_db", feature = "fts5"))]
            counted: core::cell::Cell::new(false),
            #[cfg(feature = "sql")]
            changes: core::cell::Cell::new(0),
            #[cfg(feature = "sql")]
            total_changes: core::cell::Cell::new(0),
            #[cfg(feature = "sql")]
            prng: crate::func::Prng::new(seed),
            #[cfg(feature = "sql")]
            pending: core::cell::Cell::new(0),
            #[cfg(feature = "sql")]
            case_like: core::cell::Cell::new(false),
            #[cfg(feature = "triggers")]
            raise_msg: core::cell::RefCell::new(AVec::new()),
            #[cfg(feature = "json")]
            json_docs: core::cell::RefCell::new(AVec::new()),
            #[cfg(feature = "fts5")]
            fts_rows: core::cell::RefCell::new(AVec::new()),
            #[cfg(feature = "fts5_options")]
            locale_hdr: {
                // (Its own stream: `random()`'s draws do not move.)
                let p = crate::func::Prng::new(seed ^ 0x6c6f_6361_6c65_6864);
                let mut h = [0; 16];
                for (d, s) in h
                    .iter_mut()
                    .zip((0..2).flat_map(|_| p.next_u64().to_le_bytes()))
                {
                    *d = s;
                }
                h
            },
            #[cfg(feature = "utf16")]
            enc: core::cell::Cell::new(crate::record::TextEnc::Utf8),
            #[cfg(feature = "datetime")]
            now: core::cell::Cell::new(None),
            #[cfg(feature = "datetime")]
            now_owner: core::cell::Cell::new(0),
            #[cfg(feature = "datetime")]
            now_seq: core::cell::Cell::new(0),
            #[cfg(feature = "datetime")]
            clock: None,
            #[cfg(feature = "datetime")]
            tz: None,
        }
    }

    /// The database's text encoding (v0.16; UTF-8 without
    /// `utf16`).
    #[inline]
    pub fn text_enc(&self) -> crate::record::TextEnc {
        #[cfg(feature = "utf16")]
        return self.enc.get();
        #[cfg(not(feature = "utf16"))]
        crate::record::TextEnc::Utf8
    }

    /// One row inserted with `rowid` (an INSERT, the REPLACE
    /// verb, an upsert's insert): counted, and the new
    /// `last_insert_rowid()`.
    #[cfg(feature = "sql")]
    pub fn note_insert(&self, rowid: i64) {
        self.last_rowid.set(rowid);
        self.note_change();
    }

    /// One row updated (UPDATE, upsert DO UPDATE) or deleted
    /// (DELETE). A REPLACE conflict's deletions are not counted,
    /// as on the pin.
    #[cfg(feature = "sql")]
    pub fn note_change(&self) {
        self.pending.set(self.pending.get().saturating_add(1));
    }

    /// `n` rows a module's internal statements changed (v0.16,
    /// `rtree`): they join `total_changes()` at once, never
    /// `changes()`, as nested statements' changes do on the pin.
    #[cfg(feature = "rtree")]
    pub fn add_total(&self, n: i64) {
        self.total_changes
            .set(self.total_changes.get().saturating_add(n));
    }

    /// A module's internal statement changed `n` rows (leaf `fts5`):
    /// they join `total_changes()`, and are `changes()` too unless
    /// the statement that caused it counts its own.
    #[cfg(feature = "fts5")]
    #[inline(never)]
    pub fn nested(&self, n: i64) {
        self.changes.set(n);
        self.total_changes
            .set(self.total_changes.get().saturating_add(n));
    }

    /// A new statement's claim on the clock cache (v0.16,
    /// `datetime`): the cache empties, so the statement reads the
    /// clock once, on first need, and keeps that instant.
    #[cfg(feature = "datetime")]
    pub fn claim_clock(&self) -> u64 {
        let id = self.now_seq.get().wrapping_add(1);
        self.now_seq.set(id);
        self.now_owner.set(id);
        self.now.set(None);
        id
    }
    /// Statement `id` runs (v0.16, `datetime`): when another
    /// statement used the cache since, it is emptied and `id`'s.
    #[cfg(feature = "datetime")]
    pub fn own_clock(&self, id: u64) {
        if self.now_owner.get() != id {
            self.now_owner.set(id);
            self.now.set(None);
        }
    }
    /// Statement `id` is reset (v0.16, `datetime`): its next
    /// execution reads the clock again.
    #[cfg(feature = "datetime")]
    pub fn release_clock(&self, id: u64) {
        if self.now_owner.get() == id {
            self.now.set(None);
        }
    }

    /// The end of an INSERT / UPDATE / DELETE: on success its
    /// count becomes `changes()` and joins `total_changes()`; a
    /// failed statement leaves `changes()` 0.
    #[cfg(feature = "sql")]
    #[inline(never)]
    pub fn finish(&self, ok: bool) {
        let n = if ok { self.pending.get() } else { 0 };
        self.changes.set(n);
        #[cfg(all(feature = "vtab_db", feature = "fts5"))]
        self.counted.set(true);
        self.total_changes
            .set(self.total_changes.get().saturating_add(n));
        self.pending.set(0);
    }
}

/// Evaluation context: a single row, or an aggregate group (bare
/// columns read the representative row; `Agg` nodes fold the
/// group's rows), plus the connection state (`Env`) the
/// connection-state functions read — absent where an expression
/// is evaluated outside any connection (they then refuse with
/// `Unsupported`).
#[derive(Clone, Copy)]
pub struct Ctx<'x> {
    rows: Option<&'x [RowData]>,
    rep: &'x RowData,
    env: Option<&'x Env>,
    /// Where an application-defined function's call finds it.
    calls: Calls<'x>,
    /// LIKE compares case-sensitively without the connection
    /// state at hand (v0.16: a generated column's computation).
    #[cfg(feature = "sql")]
    like_cs: bool,
    /// The pin's "pure" evaluation (v0.16, `datetime`): a CHECK
    /// constraint or an index expression, where a date and time
    /// function may read neither the clock nor the time zone.
    #[cfg(feature = "datetime")]
    pure: bool,
}

impl<'x> Ctx<'x> {
    /// A single-row context.
    pub fn of(r: &'x RowData) -> Ctx<'x> {
        Ctx {
            rows: None,
            rep: r,
            env: None,
            calls: Calls::NONE,
            #[cfg(feature = "sql")]
            like_cs: false,
            #[cfg(feature = "datetime")]
            pure: false,
        }
    }
    /// The same context evaluating a CHECK constraint or an index
    /// expression (v0.16, `datetime`; see the `pure` field).
    #[cfg(feature = "datetime")]
    pub fn pure(mut self) -> Ctx<'x> {
        self.pure = true;
        self
    }
    /// What a date and time function reads (v0.16, `datetime`).
    #[cfg(feature = "datetime")]
    fn time(&self) -> crate::datetime::TimeCtx<'x> {
        crate::datetime::TimeCtx {
            env: self.env,
            pure: self.pure,
        }
    }
    /// The same context with `PRAGMA case_sensitive_like` set to
    /// `on` (v0.16).
    #[cfg(feature = "sql")]
    pub fn case_like(mut self, on: bool) -> Ctx<'x> {
        self.like_cs = on;
        self
    }
    /// An aggregate group's context: `rows` folds, `rep` supplies
    /// the bare columns.
    pub fn group(rows: &'x [RowData], rep: &'x RowData) -> Ctx<'x> {
        Ctx {
            rows: Some(rows),
            rep,
            env: None,
            calls: Calls::NONE,
            #[cfg(feature = "sql")]
            like_cs: false,
            #[cfg(feature = "datetime")]
            pure: false,
        }
    }
    /// The same context reading the connection state `env`.
    pub fn with(mut self, env: &'x Env) -> Ctx<'x> {
        self.env = Some(env);
        self.calls = env.calls();
        self
    }
    /// The same context calling the application's functions through
    /// `calls` (a generated column's, computed without the `Env`).
    #[cfg(feature = "functions")]
    pub(crate) fn with_calls(mut self, calls: Calls<'x>) -> Ctx<'x> {
        self.calls = calls;
        self
    }
    fn row(&self) -> &'x RowData {
        self.rep
    }
    /// The database's text encoding (v0.16; UTF-8 without the
    /// connection state or the `utf16` leaf).
    #[inline]
    pub fn enc(&self) -> crate::record::TextEnc {
        #[cfg(feature = "utf16")]
        if let Some(e) = self.env {
            return e.enc.get();
        }
        crate::record::TextEnc::Utf8
    }
    /// A row context over one of the group's rows, for evaluating
    /// aggregate arguments per group row (same connection state).
    fn as_row(&self, r: &'x RowData) -> Ctx<'x> {
        Ctx {
            rows: None,
            rep: r,
            env: self.env,
            calls: self.calls,
            #[cfg(feature = "sql")]
            like_cs: self.like_cs,
            #[cfg(feature = "datetime")]
            pure: self.pure,
        }
    }
}

/// The comparison-affinity class of one operand (v0.8; see the
/// module docs). `Blob` is a real class of its own — a column
/// declared without a type does *not* count as "no affinity"
/// for the TEXT rule (oracle-probed: `text_col = blob_col`
/// converts nothing, while `text_col = 1` converts the literal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmpClass {
    Numeric,
    Text,
    Blob,
    None,
}

fn class_of_affinity(aff: Affinity) -> CmpClass {
    match aff {
        Affinity::Integer | Affinity::Real | Affinity::Numeric => CmpClass::Numeric,
        Affinity::Text => CmpClass::Text,
        Affinity::Blob => CmpClass::Blob,
        #[cfg(feature = "sql")]
        Affinity::None => CmpClass::None,
    }
}

fn cmp_class(e: &RExpr) -> CmpClass {
    match e {
        RExpr::Column(_, aff, _) | RExpr::Cast(_, aff) | RExpr::AffLiteral(_, Some(aff), _) => {
            class_of_affinity(*aff)
        }
        // COLLATE is transparent to affinity (the pin's EP_Skip).
        RExpr::Collate(x, ..) => cmp_class(x),
        // A rowid reference behaves as an INTEGER-affinity
        // column (oracle-probed: `rowid = '1'` matches rowid 1).
        RExpr::Rowid(_) => CmpClass::Numeric,
        // A subquery compares as its result column (v0.17 fix: planned
        // as having no affinity, `a = (SELECT i ...)` probed an index
        // on `a` with the wrong conversion). Evaluation meets it as
        // an `AffLiteral`.
        #[cfg(feature = "expr_index")]
        RExpr::SubScalar(p) => result_affinity(p).map_or(CmpClass::None, class_of_affinity),
        #[cfg(feature = "json")]
        RExpr::Scalar(ScalarFn::Json(f), a) if f.op.is_wrapper() => {
            a.as_slice().first().map_or(CmpClass::None, cmp_class)
        }
        #[cfg(feature = "json")]
        RExpr::Scalar(ScalarFn::Json(f), _) => {
            f.op.each_affinity()
                .map_or(CmpClass::None, class_of_affinity)
        }
        _ => CmpClass::None,
    }
}

/// SQLite's comparison-affinity adjustment for `=`-family
/// operators (v0.8, generalised from the v0.4 one-column rule):
/// NUMERIC-class on exactly one side applies NUMERIC affinity
/// to the other side's value; TEXT-class against no affinity
/// applies TEXT affinity to the no-affinity side; every other
/// pairing converts nothing.
///
/// The pin's `OP_Eq` family applies the chosen affinity to BOTH
/// operands (NUMERIC to a string, TEXT to a number when either
/// operand is a string), which for a value read from a column
/// of that affinity changes nothing — but a compound subquery's
/// value may come from a core whose column has another affinity
/// (v0.16 review fix: `(SELECT 1 UNION SELECT t FROM c) = 1`
/// over TEXT t is 1 on the pin, hipp gave 0).
fn adjust_cmp(l: &RExpr, r: &RExpr, lv: OwnedValue, rv: OwnedValue) -> (OwnedValue, OwnedValue) {
    adjust_classes(cmp_class(l), cmp_class(r), lv, rv)
}

/// `adjust_cmp` over the operands' comparison classes.
#[inline(always)]
fn adjust_classes(
    lc: CmpClass,
    rc: CmpClass,
    lv: OwnedValue,
    rv: OwnedValue,
) -> (OwnedValue, OwnedValue) {
    let aff = if lc == CmpClass::Numeric || rc == CmpClass::Numeric {
        Affinity::Numeric
    } else if (lc == CmpClass::Text && rc == CmpClass::None)
        || (rc == CmpClass::Text && lc == CmpClass::None)
    {
        if !matches!(lv, OwnedValue::Text(_)) && !matches!(rv, OwnedValue::Text(_)) {
            return (lv, rv);
        }
        Affinity::Text
    } else {
        return (lv, rv);
    };
    (apply_cmp_affinity(lv, aff), apply_cmp_affinity(rv, aff))
}

/// `l = r` as a comparison of two values whose operands carry the
/// comparison affinities `la` / `ra` (`None`: no affinity), under
/// `coll` (v0.16, `foreign_keys`: the pin's foreign-key scans and
/// action programs compare a parent value with a child column so).
/// NULL equals nothing.
#[cfg(feature = "foreign_keys")]
pub(crate) fn fk_eq(
    l: &OwnedValue,
    la: Option<Affinity>,
    r: &OwnedValue,
    ra: Option<Affinity>,
    coll: Coll,
) -> bool {
    if matches!(l, OwnedValue::Null) || matches!(r, OwnedValue::Null) {
        return false;
    }
    let lc = la.map_or(CmpClass::None, class_of_affinity);
    let rc = ra.map_or(CmpClass::None, class_of_affinity);
    let (lv, rv) = adjust_classes(lc, rc, l.clone(), r.clone());
    compare_coll(&lv.as_value(), &rv.as_value(), coll) == core::cmp::Ordering::Equal
}

/// The affinity conversion of an IN over a subquery's set
/// (v0.16 review fix): the set takes each column's comparison
/// affinity from the left operand and the subquery's
/// (`exprINAffinity`) and applies it to BOTH sides, as column
/// affinity does — the left operand when it probes, every
/// set value as it is stored — so TEXT stringifies a number
/// even against a number (`1 IN (VALUES (1.0), (t))` over TEXT
/// t is 0 on the pin). A row-value IN list is such a set too:
/// the pin rewrites `(a, b) IN ((x, y), ...)` as an IN over
/// `VALUES`, so `(1, 1) IN ((x, y), (a, b))` with INTEGER x, y
/// and TEXT a, b converts the literals and x, y to TEXT, and
/// the first row matches (only the left operand was converted,
/// a silent 0).
fn adjust_set(l: &RExpr, r: &RExpr, lv: OwnedValue, rv: OwnedValue) -> (OwnedValue, OwnedValue) {
    let aff = match (cmp_class(l), cmp_class(r)) {
        (CmpClass::None, CmpClass::None) => return (lv, rv),
        (CmpClass::Numeric, _) | (_, CmpClass::Numeric) => Affinity::Numeric,
        (CmpClass::None, CmpClass::Text) | (CmpClass::Text, CmpClass::None) => Affinity::Text,
        // Two affinities, neither numeric — or BLOB against
        // none: the pin compares as stored.
        _ => return (lv, rv),
    };
    (apply_cmp_affinity(lv, aff), apply_cmp_affinity(rv, aff))
}

/// The affinity conversion of a written `IN (list)` test
/// (v0.16): the left operand's comparison affinity applies to
/// both values; a left operand without one converts nothing.
fn adjust_in(x: &RExpr, xv: OwnedValue, iv: OwnedValue) -> (OwnedValue, OwnedValue) {
    let aff = in_list_aff(x);
    (apply_cmp_affinity(xv, aff), apply_cmp_affinity(iv, aff))
}

/// The affinity `adjust_in` gives both values (`Blob` converts nothing).
fn in_list_aff(x: &RExpr) -> Affinity {
    match cmp_class(x) {
        CmpClass::Numeric => Affinity::Numeric,
        CmpClass::Text => Affinity::Text,
        CmpClass::Blob | CmpClass::None => Affinity::Blob,
    }
}

/// How an index lookup converts a probe value compared with an
/// index key `key` (v0.16, `expr_index`; the pin's
/// `indexAffinityOk` and comparison affinity): `None` when the
/// comparison's affinity makes the index unusable (a numeric
/// operand against a TEXT, BLOB or affinity-less key; a TEXT
/// column against an affinity-less key), else the affinity applied
/// to the probe (`Some(None)`: none).
#[cfg(feature = "expr_index")]
pub(crate) fn index_probe_aff(key: &RExpr, val: &RExpr) -> Option<Option<Affinity>> {
    match (cmp_class(key), cmp_class(val)) {
        (CmpClass::Numeric, _) => Some(Some(Affinity::Numeric)),
        (_, CmpClass::Numeric) => None,
        (CmpClass::Text, CmpClass::None) => Some(Some(Affinity::Text)),
        (CmpClass::None, CmpClass::Text) => None,
        _ => Some(None),
    }
}

/// How an index lookup converts the items of a written `key IN
/// (list)` (v0.16, `expr_index`): by the left operand's comparison
/// affinity alone (`adjust_in`).
#[cfg(feature = "expr_index")]
pub(crate) fn index_in_aff(key: &RExpr) -> Option<Affinity> {
    match cmp_class(key) {
        CmpClass::Numeric => Some(Affinity::Numeric),
        CmpClass::Text => Some(Affinity::Text),
        CmpClass::Blob | CmpClass::None => None,
    }
}

/// `apply_cmp_affinity` for index probes (v0.16, `expr_index`).
#[cfg(feature = "expr_index")]
pub(crate) fn probe_value(v: OwnedValue, aff: Option<Affinity>) -> OwnedValue {
    match aff {
        Some(a) => apply_cmp_affinity(v, a),
        None => v,
    }
}

fn apply_cmp_affinity(v: OwnedValue, aff: Affinity) -> OwnedValue {
    match aff {
        Affinity::Integer | Affinity::Real | Affinity::Numeric => match &v {
            OwnedValue::Text(_) | OwnedValue::Blob(_) => apply_affinity(v, Affinity::Numeric),
            _ => v,
        },
        Affinity::Text => match &v {
            OwnedValue::Integer(_) | OwnedValue::Real(_) => apply_affinity(v, Affinity::Text),
            _ => v,
        },
        Affinity::Blob => v,
        #[cfg(feature = "sql")]
        Affinity::None => v,
    }
}

/// NULL-safe equality used by IS, CASE's base form, DISTINCT and
/// GROUP BY key matching (no affinity adjustment; callers that
/// need it adjust first).
pub fn values_equal_is(a: &OwnedValue, b: &OwnedValue) -> bool {
    compare_values(&a.as_value(), &b.as_value()) == core::cmp::Ordering::Equal
}

/// `values_equal_is` under a collating sequence (v0.16).
pub fn values_equal_coll(a: &OwnedValue, b: &OwnedValue, c: Coll) -> bool {
    compare_coll(&a.as_value(), &b.as_value(), c) == core::cmp::Ordering::Equal
}

// ---------------- collating sequences (v0.16) ----------------

/// Whether an explicit `COLLATE` occurs in `e` outside any
/// subquery (the pin's `EP_Collate` flag, which every parent
/// node inherits from its operands and arguments).
pub fn has_explicit_coll(e: &RExpr) -> bool {
    let f = has_explicit_coll;
    match e {
        RExpr::Collate(_, _, implicit) => !implicit.get(),
        RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_)
        | RExpr::SubScalar(_)
        | RExpr::SubExists(_) => false,
        RExpr::InSub(x, ..)
        | RExpr::Neg(x)
        | RExpr::Pos(x)
        | RExpr::Not(x)
        | RExpr::IsNull(x, _)
        | RExpr::Cast(x, _) => f(x),
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => f(a) || f(b),
        RExpr::InList(x, l, ..) => f(x) || l.iter().any(f),
        RExpr::Between(x, a, b, _) => f(x) || f(a) || f(b),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            base.as_deref().is_some_and(f)
                || whens.iter().any(|(w, t)| f(w) || f(t))
                || otherwise.as_deref().is_some_and(f)
        }
        RExpr::Scalar(_, args) => args.iter().any(f),
        RExpr::Win(..) => false,
        RExpr::Agg { .. } => agg_parts(e).is_some_and(|p| p.args.iter().any(f)),
    }
}

/// The operand an explicit collation is inherited from (the
/// pin's `sqlite3ExprCollSeq` descent): the left operand when
/// it carries one, else the first argument / list item that
/// does, else the right operand. LIKE is the pin's
/// `like(pattern, subject)` call, so its pattern comes first.
fn explicit_child(e: &RExpr) -> Option<&RExpr> {
    let f = has_explicit_coll;
    let first = |l: &'_ [RExpr]| -> Option<usize> { l.iter().position(f) };
    match e {
        RExpr::InSub(x, ..)
        | RExpr::Neg(x)
        | RExpr::Pos(x)
        | RExpr::Not(x)
        | RExpr::IsNull(x, _) => Some(x),
        RExpr::Binary(_, a, b) => Some(if f(a) { a } else { b }),
        RExpr::Like(x, p, _) => Some(if f(p) { p } else { x }),
        RExpr::InList(x, l, ..) => {
            if f(x) {
                Some(x)
            } else {
                first(l.as_slice()).and_then(|i| l.as_slice().get(i))
            }
        }
        RExpr::Between(x, a, b, _) => Some(if f(x) {
            x
        } else if f(a) {
            a
        } else {
            b
        }),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            if let Some(b) = base.as_deref().filter(|b| f(b)) {
                return Some(b);
            }
            for (w, t) in whens.iter() {
                if f(w) {
                    return Some(w);
                }
                if f(t) {
                    return Some(t);
                }
            }
            otherwise.as_deref()
        }
        RExpr::Scalar(_, args) => first(args.as_slice()).and_then(|i| args.as_slice().get(i)),
        RExpr::Agg { .. } => {
            let args = agg_parts(e).map(|p| p.args).unwrap_or(&[]);
            first(args).and_then(|i| args.get(i))
        }
        _ => None,
    }
}

/// The collating sequence an expression carries (v0.16, the
/// pin's `sqlite3ExprCollSeq`): a column's own (BINARY when it
/// declares none — still a collation, so it beats a literal),
/// an explicit `COLLATE`'s, through CAST, else the one an
/// explicit `COLLATE` inside the expression lends it; `None`
/// for anything else (literals, functions, the rowid, scalar
/// subqueries).
pub fn expr_coll(e: &RExpr) -> Option<Coll> {
    let mut p = e;
    loop {
        match p {
            RExpr::Column(_, _, c) => return *c,
            #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
            RExpr::AffLiteral(_, _, Some(c)) => return Some(*c),
            RExpr::Collate(_, c, _) => return Some(*c),
            RExpr::Cast(x, _) | RExpr::Pos(x) => p = x,
            #[cfg(feature = "json")]
            RExpr::Scalar(ScalarFn::Json(f), a) if f.op.is_wrapper() => p = a.as_slice().first()?,
            // (A table column's, declared without one.)
            #[cfg(feature = "json")]
            RExpr::Scalar(ScalarFn::Json(f), _) if f.op.is_each_column() => {
                return Some(Coll::Binary);
            }
            _ if has_explicit_coll(p) => p = explicit_child(p)?,
            _ => return None,
        }
    }
}

/// The collation of a binary comparison `l <op> r` (v0.16, the
/// pin's `sqlite3BinaryCompareCollSeq`): an explicit collation
/// on the left, else one on the right, else the left operand's
/// column collation, else the right's, else BINARY.
pub fn binary_coll(l: &RExpr, r: &RExpr) -> Coll {
    if has_explicit_coll(l) {
        expr_coll(l)
    } else if has_explicit_coll(r) {
        expr_coll(r)
    } else {
        expr_coll(l).or_else(|| expr_coll(r))
    }
    .unwrap_or_default()
}

/// The pin's `sqlite3LogEst`: 10 * log2(x), as an integer.
#[cfg(feature = "sql")]
pub fn log_est(x: u64) -> i32 {
    const A: [i32; 8] = [0, 2, 3, 5, 6, 7, 8, 9];
    let mut x = x;
    let mut y: i32 = 40;
    if x < 8 {
        if x < 2 {
            return 0;
        }
        while x < 8 {
            y -= 10;
            x <<= 1;
        }
    } else {
        while x > 255 {
            y += 40;
            x >>= 4;
        }
        while x > 15 {
            y += 10;
            x >>= 1;
        }
    }
    A.get((x & 7) as usize).copied().unwrap_or(0) + y - 10
}

/// Call `f` on every direct child of `e` that evaluates against the
/// same row (subquery plans are other cores and are not entered).
#[cfg(feature = "sql")]
pub(crate) fn each_child<'x>(e: &'x RExpr, f: &mut dyn FnMut(&'x RExpr)) {
    match e {
        RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_)
        | RExpr::SubScalar(_)
        | RExpr::SubExists(_) => {}
        RExpr::InSub(x, ..)
        | RExpr::Neg(x)
        | RExpr::Pos(x)
        | RExpr::Not(x)
        | RExpr::IsNull(x, _)
        | RExpr::Cast(x, _)
        | RExpr::Collate(x, ..) => f(x),
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => {
            f(a);
            f(b);
        }
        RExpr::InList(x, l, ..) => {
            f(x);
            l.iter().for_each(f);
        }
        RExpr::Between(x, a, b, _) => {
            f(x);
            f(a);
            f(b);
        }
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            if let Some(b) = base {
                f(b);
            }
            for (w, t) in whens.iter() {
                f(w);
                f(t);
            }
            if let Some(o) = otherwise {
                f(o);
            }
        }
        RExpr::Scalar(_, args) | RExpr::Agg { args, .. } | RExpr::Win(_, args) => {
            args.iter().for_each(f)
        }
    }
}

/// Whether resolved expression `e` uses an unknown collation
/// (`Coll::Unknown`) where the pin looks one up in code generation
/// (v0.17, `sql`; "no such collation sequence"): a comparison's
/// (`sqlite3BinaryCompareCollSeq`: `=`, `<`, `IS`, BETWEEN, a CASE's
/// operand against each WHEN, row values), an IN list's left operand
/// (its items never: the pin compares by the left operand alone), an
/// IN subquery's against its rightmost core's item, min() / max() /
/// nullif()'s first argument with a collation (`SQLITE_FUNC_NEEDCOLL`),
/// an aggregate's or window call's DISTINCT / ORDER BY / PARTITION BY
/// key. A COLLATE that only rides along (`SELECT 1 COLLATE bogus`,
/// `x COLLATE bogus IS NULL`, LIKE, a function argument) is never
/// looked up. Subquery plans are checked where they resolve.
#[cfg(feature = "sql")]
pub(crate) fn coll_misses(e: &RExpr) -> bool {
    let u = Coll::refused;
    let k = |x: &RExpr| expr_coll(x).is_some_and(u);
    let own = match e {
        RExpr::Binary(op, l, r) if is_cmp_op(*op) => u(binary_coll(l, r)),
        RExpr::Between(x, a, b, _) => u(binary_coll(x, a)) || u(binary_coll(x, b)),
        RExpr::InList(x, l, ..) => !l.is_empty() && k(x),
        RExpr::InSub(x, plan, _) => {
            let core = plan.compound.as_slice().last().map_or(&**plan, |(_, t)| t);
            let items = match core.values.as_slice().first() {
                Some(r) if core.items.is_empty() => r.as_slice(),
                _ => core.items.as_slice(),
            };
            match &**x {
                RExpr::Scalar(ScalarFn::Vector, xs) => xs
                    .iter()
                    .zip(items.iter())
                    .any(|(x, i)| u(binary_coll(x, i))),
                x => items.first().map_or_else(|| k(x), |i| u(binary_coll(x, i))),
            }
        }
        RExpr::Case {
            base: Some(b),
            whens,
            ..
        } => whens.iter().any(|(w, _)| u(binary_coll(b, w))),
        RExpr::Scalar(ScalarFn::MinN | ScalarFn::MaxN | ScalarFn::Nullif, args) => {
            u(args_coll(args.as_slice()))
        }
        RExpr::Agg { .. } => agg_parts(e).is_some_and(|p| {
            (matches!(p.kind, AggKind::Min | AggKind::Max) && u(args_coll(p.args)))
                || (p.distinct && p.args.iter().any(k))
                || p.inputs().get(p.args.len()..).unwrap_or(&[]).iter().any(k)
        }),
        #[cfg(feature = "window")]
        RExpr::Win(w, kids) => {
            let kids = kids.as_slice();
            let keys = w.nargs.saturating_add(usize::from(w.filter));
            (matches!(
                w.func,
                crate::window::WinFn::Agg(AggKind::Min | AggKind::Max)
            ) && u(args_coll(kids.get(..w.nargs).unwrap_or(&[]))))
                || kids.get(keys..).unwrap_or(&[]).iter().any(k)
        }
        _ => false,
    };
    own || {
        let mut any = false;
        each_child(e, &mut |c| any = any || coll_misses(c));
        any
    }
}

/// The collation a collation-sensitive function or aggregate
/// uses (v0.16; the pin's `SQLITE_FUNC_NEEDCOLL` rule for
/// min / max / nullif): the first argument that has one.
pub fn args_coll(args: &[RExpr]) -> Coll {
    args.iter().find_map(expr_coll).unwrap_or_default()
}

/// Each expression's collation, BINARY when it has none
/// (v0.16): the per-term collations of GROUP BY, DISTINCT and
/// compound result columns.
pub fn exprs_colls(es: &[RExpr]) -> AVec<Coll> {
    let mut out = AVec::new();
    for e in es {
        out.push(expr_coll(e).unwrap_or_default());
    }
    out
}

/// Whether `e` is constant (v0.16): it reads no column, rowid,
/// subquery or aggregate (a VALUES core of constant rows is the
/// pin's co-routine; see `session::core_colls`).
pub fn is_constant(e: &RExpr) -> bool {
    match e {
        RExpr::Literal(_) | RExpr::AffLiteral(..) => true,
        RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_)
        | RExpr::SubScalar(_)
        | RExpr::SubExists(_)
        | RExpr::InSub(..)
        | RExpr::Agg { .. } => false,
        RExpr::Neg(x)
        | RExpr::Pos(x)
        | RExpr::Not(x)
        | RExpr::IsNull(x, _)
        | RExpr::Cast(x, _)
        | RExpr::Collate(x, ..) => is_constant(x),
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => is_constant(a) && is_constant(b),
        RExpr::InList(x, l, ..) => is_constant(x) && l.iter().all(is_constant),
        RExpr::Between(x, a, b, _) => is_constant(x) && is_constant(a) && is_constant(b),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            base.as_deref().is_none_or(is_constant)
                && whens.iter().all(|(w, t)| is_constant(w) && is_constant(t))
                && otherwise.as_deref().is_none_or(is_constant)
        }
        // RAISE() is never folded (v0.16, `triggers`): it fails only
        // where evaluation reaches it.
        #[cfg(feature = "triggers")]
        RExpr::Scalar(ScalarFn::Raise(_), _) => false,
        RExpr::Scalar(_, args) => args.iter().all(is_constant),
        RExpr::Win(..) => false,
    }
}

/// An integer literal's truth (`None` for any other expression),
/// after the pin's `sqlite3ExprSimplifiedAndOr`: an AND over a false
/// one is false, an OR over a true one true, and an AND over a true
/// one (an OR over a false one) is its other operand (v0.17 fix:
/// `x AND (0 OR 0)` is 0 on the pin without computing `x`).
pub(crate) fn int_lit(e: &RExpr) -> Option<bool> {
    match e {
        RExpr::Literal(OwnedValue::Integer(i)) => Some(*i != 0),
        RExpr::Binary(op @ (BinOp::And | BinOp::Or), a, b) => {
            let or = *op == BinOp::Or;
            let (x, y) = (int_lit(a), int_lit(b));
            if x == Some(or) || y == Some(or) {
                Some(or)
            } else if x == Some(!or) {
                y
            } else if y == Some(!or) {
                x
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Whether `e` holds a failed subquery's deferred error
/// (`RExpr::Raise`, v0.16 review fix). The pin codes an AND /
/// OR whose operand has a subquery as a short-circuit jump, so
/// `0 AND (SELECT abs(-9223372036854775808))` is 0 there; without
/// a subquery both operands run (`0 AND abs(b)` raises).
fn has_raise(e: &RExpr) -> bool {
    match e {
        RExpr::Raise(_) => true,
        RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::SubScalar(_)
        | RExpr::SubExists(_)
        | RExpr::InSub(..) => false,
        RExpr::Agg { args, .. } | RExpr::Scalar(_, args) | RExpr::Win(_, args) => {
            args.iter().any(has_raise)
        }
        RExpr::Neg(x)
        | RExpr::Pos(x)
        | RExpr::Not(x)
        | RExpr::IsNull(x, _)
        | RExpr::Cast(x, _)
        | RExpr::Collate(x, ..) => has_raise(x),
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => has_raise(a) || has_raise(b),
        RExpr::InList(x, l, ..) => has_raise(x) || l.iter().any(has_raise),
        RExpr::Between(x, a, b, _) => has_raise(x) || has_raise(a) || has_raise(b),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            base.as_deref().is_some_and(has_raise)
                || whens.iter().any(|(w, t)| has_raise(w) || has_raise(t))
                || otherwise.as_deref().is_some_and(has_raise)
        }
    }
}

/// The collation of an IN list's membership test (v0.16): the
/// left operand's alone (explicit `COLLATE`, else its column's),
/// never an item's. CI against the 3.54.1 pin: `'A' IN ('a'
/// COLLATE NOCASE)` is 0 there; the 3.53 stand-in rewrote a single
/// constant item to `x = +item` and gave 1 (the binary rule). That
/// a single item's column collation is ignored too is inferred.
fn in_list_coll(x: &RExpr) -> Coll {
    expr_coll(x).unwrap_or_default()
}

fn cmp_op<E>(op: BinOp, l: &RExpr, r: &RExpr, ctx: &Ctx<'_>) -> Result<OwnedValue, E> {
    let lv = eval_body::<E>(l, ctx)?;
    let rv = eval_body::<E>(r, ctx)?;
    cmp_values::<E>(op, l, r, lv, rv, ctx.enc())
}

/// `cmp_op` over its operands' values (out of line: `cmp_op` is
/// on the stack once per level of a comparison chain).
#[inline(never)]
fn cmp_values<E>(
    op: BinOp,
    l: &RExpr,
    r: &RExpr,
    lv: OwnedValue,
    rv: OwnedValue,
    enc: crate::record::TextEnc,
) -> Result<OwnedValue, E> {
    let (lv, rv) = adjust_cmp(l, r, lv, rv);
    // v0.16: the comparison's collating sequence (column
    // COLLATE clauses used to be ignored).
    let coll = binary_coll(l, r);
    if matches!(op, BinOp::Is | BinOp::IsNot) {
        let eq = values_equal_coll(&lv, &rv, coll);
        return Ok(bool_val(if op == BinOp::Is { eq } else { !eq }));
    }
    if matches!(lv, OwnedValue::Null) || matches!(rv, OwnedValue::Null) {
        return Ok(OwnedValue::Null);
    }
    let ord = crate::record::compare_coll_in(&lv.as_value(), &rv.as_value(), coll, enc);
    use core::cmp::Ordering::*;
    let b = match op {
        BinOp::Eq => ord == Equal,
        BinOp::Ne => ord != Equal,
        BinOp::Lt => ord == Less,
        BinOp::Le => ord != Greater,
        BinOp::Gt => ord == Greater,
        BinOp::Ge => ord != Less,
        _ => return Err(Error::Unsupported),
    };
    Ok(bool_val(b))
}

fn arith<E>(op: BinOp, l: &RExpr, r: &RExpr, ctx: &Ctx<'_>) -> Result<OwnedValue, E> {
    let lv = eval_body::<E>(l, ctx)?;
    let rv = eval_body::<E>(r, ctx)?;
    #[cfg(feature = "utf16")]
    if ctx.enc() != crate::record::TextEnc::Utf8 {
        let r = arith_values::<E>(op, blob_text(lv, ctx), blob_text(rv, ctx))?;
        // `||` joins the UTF-16 bytes: a high surrogate at the end of
        // the left side pairs with a low one starting the right.
        if let OwnedValue::Text(t) = &r
            && let Some(c) = crate::utf16::canon(t.as_slice())
        {
            return Ok(OwnedValue::Text(c));
        }
        return Ok(r);
    }
    arith_values::<E>(op, lv, rv)
}

/// A BLOB read as text (or as a number through text) in a UTF-16
/// database (v0.16, `utf16`): its bytes decode from UTF-16, as the
/// pin's blob-to-text conversion does (`x'3100' + 1` is 2 in
/// UTF-16le). Anything else, or any value in a UTF-8 database, is
/// returned as it is.
#[cfg(feature = "utf16")]
pub(crate) fn blob_text(v: OwnedValue, ctx: &Ctx<'_>) -> OwnedValue {
    match v {
        OwnedValue::Blob(b) if ctx.enc() != crate::record::TextEnc::Utf8 => {
            OwnedValue::Text(crate::utf16::decode(b.as_slice(), ctx.enc()))
        }
        v => v,
    }
}

/// A value as the pin's `sqlite3_value_text` reads it in a UTF-16
/// database (v0.16, `utf16`; the LIKE operator): a BLOB's bytes
/// through the pin's UTF-16 → UTF-8 conversion, a TEXT's `view`.
#[cfg(feature = "utf16")]
fn text_view(v: OwnedValue, ctx: &Ctx<'_>) -> OwnedValue {
    match v {
        OwnedValue::Blob(b) if ctx.enc() != crate::record::TextEnc::Utf8 => {
            OwnedValue::Text(crate::utf16::decode_pin(b.as_slice(), ctx.enc()))
        }
        OwnedValue::Text(t) if ctx.enc() != crate::record::TextEnc::Utf8 => {
            match crate::utf16::view(t.as_slice()) {
                Some(v) => OwnedValue::Text(v),
                None => OwnedValue::Text(t),
            }
        }
        v => v,
    }
}

/// A value read as a number (unary minus, `randomblob(N)`): in a
/// UTF-16 database a BLOB is read through its UTF-16 text
/// (`blob_text`; `-x'32002E003500'` is -2.5 in UTF-16le).
#[cfg(feature = "utf16")]
fn num_arg(v: OwnedValue, ctx: &Ctx<'_>) -> OwnedValue {
    blob_text(v, ctx)
}

#[cfg(not(feature = "utf16"))]
#[inline(always)]
fn num_arg(v: OwnedValue, _ctx: &Ctx<'_>) -> OwnedValue {
    v
}

/// `CAST(x AS ...)` in the context's database (v0.16, `utf16`): in
/// a UTF-16 database a BLOB cast to another type is first read as
/// UTF-16 text, and a TEXT or number cast to BLOB takes its UTF-16
/// bytes.
#[cfg(feature = "utf16")]
fn cast_in(v: OwnedValue, aff: Affinity, ctx: &Ctx<'_>) -> OwnedValue {
    if ctx.enc() != crate::record::TextEnc::Utf8 {
        if aff == Affinity::Blob {
            if let OwnedValue::Blob(_) | OwnedValue::Null = v {
                return v;
            }
            let t = to_text(&v).unwrap_or_default();
            return OwnedValue::Blob(crate::utf16::encode(t.as_slice(), ctx.enc()));
        }
        return cast_value(&blob_text(v, ctx), aff);
    }
    cast_value(&v, aff)
}

/// `arith` over its operands' values (out of line: `arith` is on
/// the stack once per level of an arithmetic chain).
#[inline(never)]
pub(crate) fn arith_values<E>(op: BinOp, lv: OwnedValue, rv: OwnedValue) -> Result<OwnedValue, E> {
    if matches!(op, BinOp::Concat) {
        if matches!(lv, OwnedValue::Null) || matches!(rv, OwnedValue::Null) {
            return Ok(OwnedValue::Null);
        }
        // Always TEXT, blob operands included (the pin's
        // OP_Concat; v0.16 — hipp answered a BLOB).
        let mut out = to_text(&lv).unwrap_or_default();
        out.extend_from_slice(to_text(&rv).unwrap_or_default().as_slice());
        return Ok(OwnedValue::Text(out));
    }
    let (Some(a), Some(b)) = (to_number(&lv), to_number(&rv)) else {
        return Ok(OwnedValue::Null);
    };
    if matches!(op, BinOp::Mod) {
        // The pin's OP_Remainder (v0.16 fix): two INTEGER-classed
        // operands give an INTEGER; otherwise each operand's
        // integer value (`int_value`: a text operand's integer
        // *prefix*) is taken and the result is a REAL.
        if let (Num::Int(x), Num::Int(y)) = (a, b) {
            if y == 0 {
                return Ok(OwnedValue::Null);
            }
            return Ok(OwnedValue::Integer(x.wrapping_rem(y)));
        }
        let (x, y) = (int_value(&lv), int_value(&rv));
        if y == 0 {
            return Ok(OwnedValue::Null);
        }
        return Ok(OwnedValue::Real(x.wrapping_rem(y) as f64));
    }
    if matches!(op, BinOp::Div) {
        return Ok(match (a, b) {
            (Num::Int(x), Num::Int(y)) => {
                if y == 0 {
                    OwnedValue::Null
                } else if x == i64::MIN && y == -1 {
                    OwnedValue::Real(-(x as f64))
                } else {
                    OwnedValue::Integer(x / y)
                }
            }
            (x, y) => {
                let d = y.as_f64();
                if d == 0.0 {
                    OwnedValue::Null
                } else {
                    real_value(x.as_f64() / d)
                }
            }
        });
    }
    // Add / Sub / Mul.
    if let (Num::Int(x), Num::Int(y)) = (a, b) {
        let r = match op {
            BinOp::Add => x.checked_add(y),
            BinOp::Sub => x.checked_sub(y),
            BinOp::Mul => x.checked_mul(y),
            _ => return Err(Error::Unsupported),
        };
        if let Some(v) = r {
            return Ok(OwnedValue::Integer(v));
        }
        // Integer overflow: SQLite computes in real (its rule for
        // +,-,* overflow is an error for +,- in strict contexts;
        // the expression operators yield a real approximation —
        // recorded as a hipp divergence only for +,- overflow).
    }
    let (x, y) = (a.as_f64(), b.as_f64());
    Ok(real_value(match op {
        BinOp::Add => x + y,
        BinOp::Sub => x - y,
        BinOp::Mul => x * y,
        _ => return Err(Error::Unsupported),
    }))
}

/// A REAL result as the pin stores it: a NaN (`inf - inf`,
/// `0 * inf`, `inf / inf`) is NULL (`sqlite3VdbeMemSetDouble`;
/// v0.16 review fix: hipp answered a NaN REAL, which rendered
/// as 0.0 and was written to the file).
pub fn real_value(r: f64) -> OwnedValue {
    if r.is_nan() {
        OwnedValue::Null
    } else {
        OwnedValue::Real(r)
    }
}

/// Decode text the way the pin's `sqlite3Utf8Read` walks a
/// LIKE / GLOB operand (v0.16): the value ends at its first
/// NUL byte (the pin reads it as a C string); a lead byte >=
/// 0xC0 takes every following continuation byte; overlong
/// forms, surrogates and U+FFFE / U+FFFF read as U+FFFD;
/// stray continuation and ASCII bytes read as themselves.
fn pattern_chars(b: &[u8]) -> AVec<u32> {
    let mut out = AVec::new();
    let mut i = 0;
    while let Some((c, n)) = pattern_char_at(b, i) {
        out.push(c);
        i = n;
    }
    out
}

/// One character of `pattern_chars` at byte `i`: the code point
/// and the next character's byte offset; None at the end (or
/// the first NUL). The LIKE / GLOB subject is walked with this
/// directly rather than decoded into a list (v0.16 review fix:
/// four bytes per character of a subject up to the 1e9-byte
/// limit).
fn pattern_char_at(b: &[u8], i: usize) -> Option<(u32, usize)> {
    let c0 = *b.get(i)?;
    if c0 == 0 {
        return None;
    }
    let mut i = i + 1;
    let mut c = u32::from(c0);
    if c >= 0xc0 {
        // `sqlite3Utf8Trans1`: the lead byte's payload bits.
        c = match c0 {
            0xc0..=0xdf => c - 0xc0,
            0xe0..=0xef => c - 0xe0,
            0xf0..=0xf7 => c - 0xf0,
            0xf8..=0xfb => c - 0xf8,
            0xfc..=0xfd => c - 0xfc,
            _ => 0,
        };
        while let Some(&n) = b.get(i) {
            if n & 0xc0 != 0x80 {
                break;
            }
            c = c.wrapping_shl(6) | u32::from(n & 0x3f);
            i += 1;
        }
        if c < 0x80 || (c & 0xFFFF_F800) == 0xD800 || (c & 0xFFFF_FFFE) == 0xFFFE {
            c = 0xFFFD;
        }
    }
    Some((c, i))
}

/// The pin's `compareInfo` (v0.16): the wildcard characters
/// (0 = disabled), the escape / class character, and whether
/// ASCII letters match case-insensitively.
#[derive(Clone, Copy)]
struct PatInfo {
    all: u32,
    one: u32,
    /// LIKE's ESCAPE character, GLOB's `[` (0: none).
    other: u32,
    /// `other` opens a character class (GLOB) rather than
    /// escaping the next character (LIKE).
    set: bool,
    nocase: bool,
}

fn fold(c: u32) -> u32 {
    if (u32::from(b'A')..=u32::from(b'Z')).contains(&c) {
        c + 32
    } else {
        c
    }
}

/// Whether the single-character pattern element at `pat[p]`
/// matches `ch`; `Some(len)` gives the element's length in
/// pattern characters. A lone trailing escape and an
/// unterminated class never match (the pin's NOMATCH).
fn element_match(pat: &[u32], p: usize, ch: Option<u32>, info: PatInfo) -> Option<usize> {
    let c = *pat.get(p)?;
    let ch = ch?;
    if info.other != 0 && c == info.other {
        if !info.set {
            let lit = *pat.get(p + 1)?;
            let ok = lit == ch || (info.nocase && lit < 0x80 && ch < 0x80 && fold(lit) == fold(ch));
            return ok.then_some(2);
        }
        // A GLOB class `[...]`: `^` inverts, a leading `]` is a
        // member, `a-z` is a range unless the `-` is last.
        let at = |q: usize| pat.get(q).copied();
        let mut q = p + 1;
        let (mut seen, mut invert, mut prior) = (false, false, 0u32);
        let mut c2 = at(q);
        q += 1;
        if c2 == Some(u32::from(b'^')) {
            invert = true;
            c2 = at(q);
            q += 1;
        }
        if c2 == Some(u32::from(b']')) {
            seen = ch == u32::from(b']');
            c2 = at(q);
            q += 1;
        }
        while let Some(x) = c2 {
            if x == u32::from(b']') {
                break;
            }
            if x == u32::from(b'-') && at(q).is_some_and(|n| n != u32::from(b']')) && prior > 0 {
                let hi = at(q).unwrap_or(0);
                q += 1;
                if ch >= prior && ch <= hi {
                    seen = true;
                }
                prior = 0;
            } else {
                if ch == x {
                    seen = true;
                }
                prior = x;
            }
            c2 = at(q);
            q += 1;
        }
        return (c2.is_some() && seen != invert).then_some(q - p);
    }
    if c == ch || (info.nocase && c < 0x80 && ch < 0x80 && fold(c) == fold(ch)) {
        return Some(1);
    }
    (info.one != 0 && c == info.one).then_some(1)
}

/// The pin's `patternCompare` (v0.16; v0.4 had a recursive
/// LIKE-only matcher that read invalid UTF-8 as empty and ran
/// in exponential time). Every pattern element but the
/// all-wildcard matches exactly one character, so the classic
/// single-backtrack-point scan decides exactly what the pin's
/// recursive search decides, iteratively and in O(n*m).
fn pattern_match(pat: &[u32], s: &[u8], info: PatInfo) -> bool {
    // `i` is a byte offset into the subject, which is decoded one
    // character at a time (`pattern_char_at`).
    let (mut p, mut i) = (0usize, 0usize);
    let mut back: Option<(usize, usize)> = None;
    loop {
        let cur = pattern_char_at(s, i);
        if let Some(&c) = pat.get(p) {
            if info.all != 0 && c == info.all {
                p += 1;
                back = Some((p, i));
                continue;
            }
            if let Some(n) = element_match(pat, p, cur.map(|(c, _)| c), info) {
                p += n;
                i = cur.map_or(i, |(_, next)| next);
                continue;
            }
        } else if cur.is_none() {
            return true;
        }
        match back.and_then(|(bp, bi)| pattern_char_at(s, bi).map(|(_, next)| (bp, next))) {
            Some((bp, bn)) => {
                back = Some((bp, bn));
                p = bp;
                i = bn;
            }
            None => return false,
        }
    }
}

/// Whether `PRAGMA case_sensitive_like` is on for this
/// evaluation (v0.16; off without the connection state).
fn case_like(ctx: &Ctx<'_>) -> bool {
    #[cfg(feature = "sql")]
    {
        ctx.like_cs || ctx.env.is_some_and(|e| e.case_like.get())
    }
    #[cfg(not(feature = "sql"))]
    {
        let _ = ctx;
        false
    }
}

/// The pin's `likeFunc` (v0.16): `like(pattern, subject[,
/// escape])` / `glob(pattern, subject)`, and the LIKE / GLOB
/// operators built on them. A pattern over 50,000 bytes is
/// `PatternTooComplex`; a NULL escape gives NULL, one that is
/// not exactly one character `EscapeNotSingleChar` (both
/// checked before the NULL operands); a NULL pattern or subject
/// gives NULL. LIKE folds ASCII letters only (`'ä' LIKE 'Ä'`
/// is 0, as on the pin).
pub fn like_glob<E>(
    pat: &OwnedValue,
    subject: &OwnedValue,
    esc: Option<&OwnedValue>,
    glob: bool,
    case_sensitive: bool,
) -> Result<OwnedValue, E> {
    if to_text(pat).map_or(0, |t| t.len()) > 50_000 {
        return Err(Error::Schema {
            kind: SchemaKind::PatternTooComplex,
        });
    }
    let mut info = if glob {
        PatInfo {
            all: u32::from(b'*'),
            one: u32::from(b'?'),
            other: u32::from(b'['),
            set: true,
            nocase: false,
        }
    } else {
        PatInfo {
            all: u32::from(b'%'),
            one: u32::from(b'_'),
            other: 0,
            set: false,
            nocase: !case_sensitive,
        }
    };
    if let Some(e) = esc {
        let Some(t) = to_text(e) else {
            return Ok(OwnedValue::Null);
        };
        let chars = pattern_chars(t.as_slice());
        let [c] = chars.as_slice() else {
            return Err(Error::Schema {
                kind: SchemaKind::EscapeNotSingleChar,
            });
        };
        info.other = *c;
        if *c == info.all {
            info.all = 0;
        }
        if *c == info.one {
            info.one = 0;
        }
    }
    let (Some(p), Some(x)) = (to_text(pat), to_text(subject)) else {
        return Ok(OwnedValue::Null);
    };
    let p = pattern_chars(p.as_slice());
    Ok(bool_val(pattern_match(p.as_slice(), x.as_slice(), info)))
}

/// The characters of a text as the pin's C functions walk it
/// (v0.16 fix): up to the first NUL, a lead byte of 0xc0 or more
/// taking the continuation bytes after it (`SQLITE_SKIP_UTF8`),
/// any other byte one character on its own — invalid UTF-8
/// included (v0.15 read invalid UTF-8 as no characters, or as
/// bytes, and counted past a NUL).
///
/// An iterator, not a list: `length()` / `substr()` of a large
/// text walk it once without allocating (v0.16 review fix — a
/// collected list took 16 bytes per character, so
/// `length(printf('%*.*s', 999999999, 5, 'x'))` was killed for
/// memory where the pin answers).
fn char_ranges(t: &[u8]) -> CharRanges<'_> {
    CharRanges { t, i: 0 }
}

/// The byte ranges `char_ranges` yields.
struct CharRanges<'a> {
    t: &'a [u8],
    i: usize,
}

impl Iterator for CharRanges<'_> {
    type Item = (usize, usize);
    fn next(&mut self) -> Option<(usize, usize)> {
        let i = self.i;
        let c = *self.t.get(i)?;
        if c == 0 {
            return None;
        }
        let mut j = i + 1;
        if c >= 0xc0 {
            while self.t.get(j).is_some_and(|b| (*b & 0xc0) == 0x80) {
                j += 1;
            }
        }
        self.i = j;
        Some((i, j))
    }
}

/// `length(X)` (v0.16 fix): a BLOB's bytes; a TEXT's characters
/// up to its first NUL (`char_ranges`); a number's text form's
/// bytes.
fn char_len(v: &OwnedValue) -> i64 {
    match v {
        OwnedValue::Text(t) => char_ranges(t.as_slice()).count() as i64,
        OwnedValue::Blob(t) => t.len() as i64,
        OwnedValue::Integer(_) | OwnedValue::Real(_) => {
            to_text(v).map(|t| t.len()).unwrap_or(0) as i64
        }
        OwnedValue::Null => 0,
    }
}

/// The text a C function sees for a value (`sqlite3_value_text`):
/// its bytes up to the first NUL.
fn c_text(t: &[u8]) -> &[u8] {
    match t.iter().position(|b| *b == 0) {
        Some(i) => t.get(..i).unwrap_or(t),
        None => t,
    }
}

/// The pin's `instrFunc` (v0.16 fix): two BLOBs search bytes;
/// otherwise both sides as text, counting characters (a lead
/// byte's continuation bytes are skipped). An empty needle is at
/// 1; not found is 0.
fn instr_value(x: &OwnedValue, y: &OwnedValue) -> OwnedValue {
    if matches!(x, OwnedValue::Null) || matches!(y, OwnedValue::Null) {
        return OwnedValue::Null;
    }
    let is_text = !(matches!(x, OwnedValue::Blob(_)) && matches!(y, OwnedValue::Blob(_)));
    let (Some(h), Some(n)) = (to_text(x), to_text(y)) else {
        return OwnedValue::Null;
    };
    let (h, n) = (h.as_slice(), n.as_slice());
    if n.is_empty() {
        return OwnedValue::Integer(1);
    }
    let mut pos = 1i64;
    let mut i = 0usize;
    while n.len() <= h.len().saturating_sub(i) {
        if h.get(i..i + n.len()) == Some(n) {
            return OwnedValue::Integer(pos);
        }
        pos += 1;
        i += 1;
        while is_text && h.get(i).is_some_and(|b| (*b & 0xc0) == 0x80) {
            i += 1;
        }
    }
    OwnedValue::Integer(0)
}

/// The pin's `trimFunc` (v0.16 fix): the trim set is the second
/// argument's characters up to its first NUL (one space when
/// absent; nothing to trim when empty), each matched as its whole
/// byte sequence against either end of the first argument's
/// bytes. Always TEXT.
fn trim_value(f: ScalarFn, v: &[OwnedValue]) -> OwnedValue {
    if v.iter().any(|x| matches!(x, OwnedValue::Null)) {
        return OwnedValue::Null;
    }
    let Some(text) = v.first().and_then(to_text) else {
        return OwnedValue::Null;
    };
    let set: AVec<u8> = match v.get(1) {
        Some(c) => to_text(c).unwrap_or_default(),
        None => {
            let mut c = AVec::new();
            c.push(b' ');
            c
        }
    };
    let set = c_text(set.as_slice());
    let mut z = text.as_slice();
    let hit = |z: &[u8], front: bool| -> Option<usize> {
        char_ranges(set).find_map(|(a, b)| {
            let ch = set.get(a..b)?;
            let ok = if front {
                z.starts_with(ch)
            } else {
                z.ends_with(ch)
            };
            ok.then_some(ch.len())
        })
    };
    if !set.is_empty() {
        if f != ScalarFn::Rtrim {
            while let Some(k) = hit(z, true).filter(|_| !z.is_empty()) {
                z = z.get(k..).unwrap_or(&[]);
            }
        }
        if f != ScalarFn::Ltrim {
            while let Some(k) = hit(z, false).filter(|_| !z.is_empty()) {
                z = z.get(..z.len() - k).unwrap_or(&[]);
            }
        }
    }
    let mut out = AVec::new();
    out.extend_from_slice(z);
    OwnedValue::Text(out)
}

/// Evaluate the arguments a function call needs only lazily
/// (v0.16 fix): `coalesce` / `ifnull` stop at the first non-NULL,
/// `iif` / `if` evaluate only the chosen branch, `likely` & co.
/// are their first argument — the pin compiles them inline and
/// never evaluates the rest (`coalesce(1, abs(<i64 min>))` is 1
/// there; hipp raised "integer overflow").
fn eval_lazy<E>(f: ScalarFn, args: &[RExpr], ctx: &Ctx<'_>) -> Option<Result<OwnedValue, E>> {
    match f {
        #[cfg(feature = "triggers")]
        ScalarFn::Raise(k) => Some(eval_raise::<E>(k, args, ctx)),
        ScalarFn::Coalesce => {
            for a in args {
                match eval_body::<E>(a, ctx) {
                    Ok(OwnedValue::Null) => {}
                    other => return Some(other),
                }
            }
            Some(Ok(OwnedValue::Null))
        }
        ScalarFn::Iif => {
            let mut i = 0usize;
            while let (Some(c), Some(t)) = (args.get(i), args.get(i + 1)) {
                match cond_body::<E>(c, ctx, true) {
                    Err(e) => return Some(Err(e)),
                    Ok(true) => return Some(eval_body::<E>(t, ctx)),
                    Ok(false) => {}
                }
                i += 2;
            }
            Some(match args.get(i) {
                Some(o) => eval_body::<E>(o, ctx),
                None => Ok(OwnedValue::Null),
            })
        }
        #[cfg(feature = "sql")]
        ScalarFn::Likely => args.first().map(|a| eval_body::<E>(a, ctx)),
        #[cfg(feature = "sql")]
        ScalarFn::Random
        | ScalarFn::Randomblob
        | ScalarFn::LastInsertRowid
        | ScalarFn::Changes
        | ScalarFn::TotalChanges => {
            let Some(env) = ctx.env else {
                return Some(Err(Error::Unsupported));
            };
            Some(match f {
                ScalarFn::Random => Ok(OwnedValue::Integer(env.prng.random())),
                ScalarFn::Randomblob => match args.first().map(|a| eval_body::<E>(a, ctx)) {
                    Some(Ok(n)) => env.prng.blob::<E>(&num_arg(n, ctx)),
                    Some(Err(e)) => Err(e),
                    None => Ok(OwnedValue::Null),
                },
                ScalarFn::LastInsertRowid => Ok(OwnedValue::Integer(env.last_rowid.get())),
                ScalarFn::Changes => Ok(OwnedValue::Integer(env.changes.get())),
                _ => Ok(OwnedValue::Integer(env.total_changes.get())),
            })
        }
        _ => None,
    }
}

fn eval_scalar<E>(f: ScalarFn, args: &[RExpr], ctx: &Ctx<'_>) -> Result<OwnedValue, E> {
    #[cfg(feature = "json")]
    if let ScalarFn::Json(j) = f {
        return eval_json_call::<E>(j, args, ctx).map(|r| r.0);
    }
    #[cfg(feature = "functions")]
    if let ScalarFn::User(u) = f {
        return eval_user::<E>(u, args, ctx).map(|r| r.0);
    }
    if let Some(r) = eval_lazy::<E>(f, args, ctx) {
        return r;
    }
    let mut vs: AVec<OwnedValue> = AVec::new();
    for a in args {
        vs.push(eval_body::<E>(a, ctx)?);
    }
    #[cfg(feature = "utf16")]
    if let Some(be) = crate::utf16::byte_order(ctx.enc()) {
        return eval_scalar16::<E>(f, args, vs, ctx, be);
    }
    scalar_values::<E>(f, args, vs.as_slice(), ctx)
}

/// Call an application-defined function: its result, with the
/// result's subtype.
#[cfg(feature = "functions")]
#[inline(never)]
fn eval_user<E>(
    f: crate::function::UserFn,
    args: &[RExpr],
    ctx: &Ctx<'_>,
) -> Result<(OwnedValue, u8), E> {
    let Some(notes) = ctx.calls.notes else {
        return Err(Error::Unsupported);
    };
    let mut vs: AVec<OwnedValue> = AVec::with_capacity(args.len());
    let mut subs: AVec<u8> = AVec::with_capacity(args.len());
    for a in args {
        let (v, sub) = match a {
            RExpr::Scalar(ScalarFn::User(g), inner) => eval_user::<E>(*g, inner.as_slice(), ctx)?,
            #[cfg(feature = "json")]
            _ => {
                let (v, json) = eval_json_arg::<E>(a, ctx)?;
                (v, if json { JSON_SUBTYPE } else { 0 })
            }
            #[cfg(not(feature = "json"))]
            _ => (eval_body::<E>(a, ctx)?, 0),
        };
        vs.push(v);
        subs.push(sub);
    }
    #[cfg(feature = "utf16")]
    let wide = ctx.enc() != crate::record::TextEnc::Utf8;
    #[cfg(feature = "utf16")]
    if wide {
        for v in vs.as_mut_slice() {
            if let OwnedValue::Text(t) = &*v
                && let Some(n) = crate::utf16::view(t.as_slice())
            {
                *v = OwnedValue::Text(n);
            }
        }
    }
    let r = crate::function::call(f, vs.as_slice(), subs.as_slice(), notes)
        .map_err(|kind| Error::Schema { kind })?;
    #[cfg(feature = "utf16")]
    if wide
        && let OwnedValue::Text(t) = &r.0
        && let Some(n) = crate::utf16::normalize(t.as_slice())
    {
        return Ok((OwnedValue::Text(n), r.1));
    }
    Ok(r)
}

/// The pin's `JSON_SUBTYPE`.
#[cfg(all(feature = "functions", feature = "json"))]
const JSON_SUBTYPE: u8 = b'J';

/// `eval_scalar` in a UTF-16 database (v0.16, `utf16`): what the
/// pin's functions see of the stored encoding. `hex()` and
/// `octet_length()` of a TEXT read its UTF-16 bytes; a BLOB
/// argument a function reads as text (or as a number) is first
/// decoded from UTF-16 (`upper(x'61006200')` is 'AB'); and a text
/// result goes through the pin's UTF-8 → UTF-16 conversion
/// (`utf16::normalize`), except from the functions that return an
/// argument as it is.
#[cfg(feature = "utf16")]
#[inline(never)]
fn eval_scalar16<E>(
    f: ScalarFn,
    args: &[RExpr],
    mut vs: AVec<OwnedValue>,
    ctx: &Ctx<'_>,
    be: bool,
) -> Result<OwnedValue, E> {
    use ScalarFn as F;
    let enc = ctx.enc();
    match (f, vs.as_slice().first()) {
        (F::Hex, Some(OwnedValue::Text(t))) => {
            let mut b = AVec::new();
            crate::utf16::encode_into(t.as_slice(), be, &mut b);
            return Ok(hex_text(b.as_slice()));
        }
        (F::OctetLength, Some(OwnedValue::Text(t))) => {
            return Ok(OwnedValue::Integer(
                crate::utf16::encoded_len(t.as_slice()) as i64
            ));
        }
        (F::OctetLength, Some(x @ (OwnedValue::Integer(_) | OwnedValue::Real(_)))) => {
            let n = to_text(x).map_or(0, |t| t.len());
            return Ok(OwnedValue::Integer(n.saturating_mul(2) as i64));
        }
        _ => {}
    }
    let all_blobs = vs.iter().all(|x| matches!(x, OwnedValue::Blob(_)));
    let pass = matches!(
        f,
        F::Coalesce | F::Nullif | F::Iif | F::MinN | F::MaxN | F::Likely | F::Typeof
    );
    #[cfg(feature = "fts5_options")]
    let pass = pass || f == F::Fts5Insttoken;
    if !pass {
        for (i, x) in vs.as_mut_slice().iter_mut().enumerate() {
            // A BLOB the function reads as bytes, or (sign() and
            // the math functions: NULL for a BLOB) not at all, stays.
            let keep_blob = match f {
                F::Length | F::OctetLength | F::Hex | F::Quote | F::Sign => true,
                #[cfg(feature = "sql")]
                F::UnistrQuote => true,
                // log(B, X) reads X with `sqlite3_value_double`,
                // through its UTF-16 text.
                #[cfg(feature = "math")]
                F::Math(m) => !(m == crate::math::MathFn::Log && i == 1),
                F::Substr => i == 0,
                F::Instr => all_blobs,
                _ => false,
            };
            match &*x {
                OwnedValue::Blob(b) if !keep_blob => {
                    *x = OwnedValue::Text(crate::utf16::decode_pin(b.as_slice(), enc));
                }
                // Text is read as the pin's conversion shows it.
                OwnedValue::Text(t) => {
                    if let Some(v) = crate::utf16::view(t.as_slice()) {
                        *x = OwnedValue::Text(v);
                    }
                }
                _ => {}
            }
        }
    }
    let r = scalar_values::<E>(f, args, vs.as_slice(), ctx)?;
    if !pass
        && let OwnedValue::Text(t) = &r
        && let Some(n) = crate::utf16::normalize(t.as_slice())
    {
        return Ok(OwnedValue::Text(n));
    }
    Ok(r)
}

/// `bytes` as upper-case hex digits (TEXT).
#[cfg_attr(not(feature = "utf16"), inline(always))]
fn hex_text(bytes: &[u8]) -> OwnedValue {
    let mut out = AVec::new();
    for b in bytes {
        let (hi, lo) = (b >> 4, b & 0xf);
        out.push(if hi < 10 { b'0' + hi } else { b'A' + hi - 10 });
        out.push(if lo < 10 { b'0' + lo } else { b'A' + lo - 10 });
    }
    OwnedValue::Text(out)
}

/// An FTS5 auxiliary function over the row its first argument's
/// handle names (v0.16, `fts5`).
#[cfg(feature = "fts5")]
fn fts5_aux<E>(
    f: crate::fts5::aux::AuxFn,
    v: &[OwnedValue],
    ctx: &Ctx<'_>,
) -> Result<OwnedValue, E> {
    use crate::fts5::aux::AuxErr;
    let err = |kind| Error::Schema { kind };
    let ctxerr = || err(SchemaKind::Fts5Context);
    let Some(OwnedValue::Integer(h)) = v.first() else {
        return Err(ctxerr());
    };
    let env = ctx.env.ok_or_else(ctxerr)?;
    let rows = env.fts_rows.try_borrow().map_err(|_| ctxerr())?;
    let row = usize::try_from(*h)
        .ok()
        .and_then(|i| rows.as_slice().get(i))
        .ok_or_else(ctxerr)?;
    #[cfg(feature = "fts4")]
    let crate::fts5::aux::Slot::Five(row) = row else {
        return Err(ctxerr());
    };
    #[cfg(not(feature = "fts4"))]
    let crate::fts5::aux::Slot::Five(row) = row;
    crate::fts5::aux::call(f, row, v.get(1..).unwrap_or(&[])).map_err(|e| match e {
        AuxErr::Args => {
            #[cfg(feature = "error_text")]
            env.notes.note(
                SchemaKind::Fts5Arguments,
                &[b"wrong number of arguments to function ", f.name(), b"()"],
            );
            err(SchemaKind::Fts5Arguments)
        }
        AuxErr::Context => ctxerr(),
        AuxErr::Range => err(SchemaKind::Fts5Context),
        AuxErr::Corrupt => err(SchemaKind::VtabCorrupt),
    })
}

/// An fts3 / fts4 auxiliary function over the row its first argument's
/// handle names (leaf `fts4`).
#[cfg(feature = "fts4")]
fn fts3_aux<E>(
    f: crate::fts3::aux::AuxFn,
    v: &[OwnedValue],
    ctx: &Ctx<'_>,
) -> Result<OwnedValue, E> {
    use crate::fts3::aux::AuxErr;
    // (NULL: another column, or the table's own on the padded side of a
    // LEFT JOIN; a negative one: no fts3 / fts4 table's column.)
    let kind = SchemaKind::Fts4Function;
    let fail = |parts: &[&[u8]]| {
        if let Some(e) = ctx.env {
            e.notes.note(kind, parts);
        }
        Error::Schema { kind }
    };
    if matches!(v.first(), Some(OwnedValue::Integer(i64::MIN..0))) {
        return Err(fail(&[
            b"unable to use function ",
            f.name(),
            b" in the requested context",
        ]));
    }
    let row = match (v.first(), ctx.env) {
        (Some(OwnedValue::Integer(h)), Some(env)) => env
            .fts_rows
            .try_borrow()
            .ok()
            .and_then(|r| r.as_slice().get(usize::try_from(*h).ok()?).cloned()),
        _ => None,
    };
    let Some(crate::fts5::aux::Slot::Three(row)) = row else {
        return Err(fail(&[b"illegal first argument to ", f.name()]));
    };
    row.call(f, v.get(1..).unwrap_or(&[])).map_err(|e| match e {
        AuxErr::Args => fail(&[b"wrong number of arguments to function ", f.name(), b"()"]),
        AuxErr::Request(c) => fail(&[b"unrecognized matchinfo request: ", &[c]]),
        AuxErr::NullMark => fail(&[b"out of memory"]),
        AuxErr::Logic => Error::Schema {
            kind: SchemaKind::Fts5Command,
        },
        AuxErr::Corrupt => Error::Schema {
            kind: SchemaKind::VtabCorrupt,
        },
    })
}

/// `fts3TokenizerFunc` with the function disabled, as it is unless
/// `SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER` turns it on.
#[cfg(feature = "fts4")]
fn fts3_tokenizer<E>(v: &[OwnedValue], ctx: &Ctx<'_>) -> Result<OwnedValue, E> {
    let kind = SchemaKind::Fts4Function;
    let fail = |parts: &[&[u8]]| {
        if let Some(e) = ctx.env {
            e.notes.note(kind, parts);
        }
        Error::Schema { kind }
    };
    if v.len() == 2 {
        return Err(fail(&[b"fts3tokenize disabled"]));
    }
    let n = v
        .first()
        .and_then(crate::fts5::aux::text_of)
        .unwrap_or_default();
    match crate::fts3::tok::Tokenizer::create(n.as_slice(), &[]) {
        Err(crate::fts3::tok::TokErr::Unknown(_)) => {
            Err(fail(&[b"unknown tokenizer: ", n.as_slice()]))
        }
        _ => Ok(OwnedValue::Null),
    }
}

/// `eval_scalar` over the evaluated argument values (one copy:
/// inlined into `eval_scalar` unless `utf16` calls it twice).
#[cfg_attr(not(feature = "utf16"), inline(always))]
fn scalar_values<E>(
    f: ScalarFn,
    args: &[RExpr],
    v: &[OwnedValue],
    ctx: &Ctx<'_>,
) -> Result<OwnedValue, E> {
    #[cfg(feature = "math")]
    if let ScalarFn::Math(m) = f {
        return Ok(crate::math::eval(m, v));
    }
    #[cfg(feature = "datetime")]
    if let ScalarFn::Date(d) = f {
        return crate::datetime::eval::<E>(d, v, ctx.time());
    }
    #[cfg(feature = "fts5")]
    match f {
        ScalarFn::Match => {
            #[cfg(feature = "error_text")]
            if let Some(env) = ctx.env {
                env.notes.say(
                    crate::error::Key::Schema(SchemaKind::Fts5Context),
                    None,
                    format_args!("unable to use function MATCH in the requested context"),
                );
            }
            return Err(Error::Schema {
                kind: SchemaKind::Fts5Context,
            });
        }
        ScalarFn::Fts5(a) => return fts5_aux::<E>(a, v, ctx),
        #[cfg(feature = "fts5_options")]
        ScalarFn::Fts5Locale => {
            let (Some(env), [l, t]) = (ctx.env, v) else {
                return Err(Error::Unsupported);
            };
            return Ok(crate::fts5::config::locale_value(&env.locale_hdr, l, t));
        }
        #[cfg(feature = "fts5_options")]
        ScalarFn::Fts5Insttoken => return Ok(v.first().cloned().unwrap_or(OwnedValue::Null)),
        #[cfg(feature = "fts5_options")]
        ScalarFn::Fts5SourceId => {
            let mut s: AVec<u8> = b"fts5: ".iter().copied().collect();
            s.extend_from_slice(crate::func::SOURCE_ID);
            return Ok(OwnedValue::Text(s));
        }
        #[cfg(feature = "fts4")]
        ScalarFn::Fts3(a) => return fts3_aux::<E>(a, v, ctx),
        #[cfg(feature = "fts4")]
        ScalarFn::Fts3Tokenizer => return fts3_tokenizer::<E>(v, ctx),
        _ => {}
    }
    let Some(v0) = v.first() else {
        // The argument-free calls.
        #[cfg(feature = "sql")]
        match f {
            ScalarFn::Printf => return Ok(OwnedValue::Null),
            ScalarFn::Char => return Ok(OwnedValue::Text(AVec::new())),
            ScalarFn::SqliteVersion => {
                let mut t = AVec::new();
                t.extend_from_slice(b"3.54.1");
                return Ok(OwnedValue::Text(t));
            }
            ScalarFn::SqliteSourceId => {
                let mut t = AVec::new();
                t.extend_from_slice(crate::func::SOURCE_ID);
                return Ok(OwnedValue::Text(t));
            }
            _ => {}
        }
        return Err(Error::Unsupported);
    };
    let v1 = v.get(1);
    Ok(match f {
        #[cfg(feature = "sql")]
        ScalarFn::BitNot => match v0 {
            OwnedValue::Null => OwnedValue::Null,
            x => OwnedValue::Integer(!int_value(x)),
        },
        #[cfg(feature = "sql")]
        ScalarFn::Vector => return Err(row_misused()),
        #[cfg(feature = "sql")]
        ScalarFn::Printf => crate::func::printf::<E>(v)?,
        #[cfg(feature = "sql")]
        ScalarFn::Quote => crate::func::quote::<E>(v0)?,
        #[cfg(feature = "sql")]
        ScalarFn::Char => crate::func::char_fn::<E>(v)?,
        #[cfg(feature = "sql")]
        ScalarFn::Unicode => crate::func::unicode(v0),
        #[cfg(feature = "sql")]
        ScalarFn::Zeroblob => crate::func::zeroblob::<E>(v0)?,
        #[cfg(feature = "sql")]
        ScalarFn::Concat => crate::func::concat::<E>(None, v)?,
        #[cfg(feature = "sql")]
        ScalarFn::ConcatWs => crate::func::concat::<E>(Some(v0), v.get(1..).unwrap_or(&[]))?,
        #[cfg(feature = "sql")]
        ScalarFn::OctetLength => crate::func::octet_length(v0),
        #[cfg(feature = "sql")]
        ScalarFn::Unhex => crate::func::unhex(v0, v1),
        #[cfg(feature = "sql")]
        ScalarFn::Unistr => crate::func::unistr::<E>(v0)?,
        #[cfg(feature = "sql")]
        ScalarFn::UnistrQuote => crate::func::unistr_quote::<E>(v0)?,
        #[cfg(feature = "sql")]
        ScalarFn::CompileoptionUsed => crate::func::compileoption_used(v0),
        #[cfg(feature = "sql")]
        ScalarFn::CompileoptionGet => crate::func::compileoption_get(int_value(v0)),
        // The pin's `(u8)sqlite3_value_int(ndim)`, and the blob's
        // bytes (text reads as its bytes).
        #[cfg(feature = "rtree")]
        ScalarFn::RtreeNode => {
            let nd = i64::from(crate::func::int64_value(v0) as i32);
            let b: &[u8] = match v1 {
                Some(OwnedValue::Blob(b) | OwnedValue::Text(b)) => b.as_slice(),
                _ => &[],
            };
            match crate::rtree::rtreenode(nd, b) {
                Some(t) => OwnedValue::Text(t),
                None => OwnedValue::Null,
            }
        }
        #[cfg(feature = "rtree")]
        ScalarFn::RtreeDepth => match v0 {
            OwnedValue::Blob(b) if b.len() >= 2 => {
                OwnedValue::Integer(i64::from(crate::rtree::depth_of(b.as_slice())))
            }
            _ => {
                return Err(Error::Schema {
                    kind: SchemaKind::RtreeDepthArgument,
                });
            }
        },
        ScalarFn::Nullif => {
            let b = v1.unwrap_or(&OwnedValue::Null);
            if !matches!(v0, OwnedValue::Null)
                && !matches!(b, OwnedValue::Null)
                && values_equal_coll(v0, b, args_coll(args))
            {
                OwnedValue::Null
            } else {
                v0.clone()
            }
        }
        ScalarFn::Typeof => {
            let name: &[u8] = match v0 {
                OwnedValue::Null => b"null",
                OwnedValue::Integer(_) => b"integer",
                OwnedValue::Real(_) => b"real",
                OwnedValue::Text(_) => b"text",
                OwnedValue::Blob(_) => b"blob",
            };
            let mut t = AVec::new();
            t.extend_from_slice(name);
            OwnedValue::Text(t)
        }
        // The pin's absFunc (v0.16): an INTEGER stays INTEGER —
        // i64::MIN is "integer overflow" —, a REAL stays REAL, and
        // TEXT / BLOB convert to REAL (`abs('5')` is 5.0).
        ScalarFn::Abs => match v0 {
            OwnedValue::Null => OwnedValue::Null,
            OwnedValue::Integer(i) => match i.checked_abs() {
                Some(a) => OwnedValue::Integer(a),
                None => {
                    return Err(Error::Schema {
                        kind: SchemaKind::IntegerOverflow,
                    });
                }
            },
            other => {
                let r = match to_number(other) {
                    Some(Num::Int(i)) => i as f64,
                    Some(Num::Real(r)) => r,
                    None => 0.0,
                };
                OwnedValue::Real(if r < 0.0 { -r } else { r })
            }
        },
        ScalarFn::Length => {
            if matches!(v0, OwnedValue::Null) {
                OwnedValue::Null
            } else {
                OwnedValue::Integer(char_len(v0))
            }
        }
        // ASCII case folding over the value's text bytes (all of
        // them); a BLOB comes back as TEXT, as on the pin (v0.16
        // fix: hipp returned the BLOB unchanged).
        ScalarFn::Upper | ScalarFn::Lower => {
            let up = f == ScalarFn::Upper;
            let Some(mut t) = to_text(v0) else {
                return Ok(OwnedValue::Null);
            };
            for b in t.as_mut_slice() {
                if up {
                    b.make_ascii_uppercase();
                } else {
                    b.make_ascii_lowercase();
                }
            }
            OwnedValue::Text(t)
        }
        // NULL reads as no bytes: `hex(NULL)` is '' on the pin
        // (v0.17 fix: hipp returned NULL).
        ScalarFn::Hex => hex_text(to_text(v0).unwrap_or_default().as_slice()),
        // The pin's `sqlite3_value_numeric_type`: a number, or a
        // text that is wholly one; a BLOB or any other text is NULL
        // (v0.16 fix, ungated: `sign(x'32')` and `sign('2x')` were 1).
        ScalarFn::Sign => match match v0 {
            OwnedValue::Text(t) => crate::record::text_to_number(t.as_slice()),
            OwnedValue::Integer(_) | OwnedValue::Real(_) => Some(v0.clone()),
            _ => None,
        }
        .as_ref()
        .and_then(to_number)
        {
            None => OwnedValue::Null,
            Some(n) => {
                let x = n.as_f64();
                OwnedValue::Integer(if x > 0.0 {
                    1
                } else if x < 0.0 {
                    -1
                } else {
                    0
                })
            }
        },
        ScalarFn::Round => {
            let Some(n) = to_number(v0) else {
                return Ok(OwnedValue::Null);
            };
            // The digit count is read as the pin's
            // `sqlite3_value_int64` reads it (a text's integer
            // prefix: '1e1' is 1), then clamped to 0..=30.
            let digits = match v1 {
                None => 0,
                Some(OwnedValue::Null) => return Ok(OwnedValue::Null),
                Some(d) => int_value(d).clamp(0, 30),
            };
            OwnedValue::Real(round_real(n.as_f64(), digits))
        }
        ScalarFn::Substr => {
            if v.iter().any(|x| matches!(x, OwnedValue::Null)) {
                return Ok(OwnedValue::Null);
            }
            let Some(text) = to_text(v0) else {
                return Ok(OwnedValue::Null);
            };
            let blob = matches!(v0, OwnedValue::Blob(_));
            // An empty BLOB is NULL: the pin's substrFunc gets no
            // pointer from `sqlite3_value_blob` for zero bytes and
            // returns nothing (v0.17 fix: hipp returned X''). An
            // empty text is a pointer to "" and answers ''.
            if blob && text.is_empty() {
                return Ok(OwnedValue::Null);
            }
            // Start and length are read as the pin's
            // `sqlite3_value_int64` reads them: a text's integer
            // prefix ('1e1' is 1), a real truncated.
            let mut start = v1.map_or(0, int_value);
            // A BLOB's units are bytes; a text's are its
            // characters up to the first NUL (v0.16 fix). Counted
            // and walked without a per-unit list (v0.16 review
            // fix: memory stays the size of the text).
            let tb = text.as_slice();
            let n = if blob {
                tb.len() as i64
            } else {
                char_ranges(tb).count() as i64
            };
            // Two-argument form: the implicit length is i64::MAX
            // (pinned on 3.54.1 by a CI probe grid — e.g.
            // substr(x, -9223372036854775808) keeps all but the last
            // character, substr(x, -27) on 26 characters keeps all).
            let mut len: i64 = match v.get(2) {
                Some(m) => int_value(m),
                None => i64::MAX,
            };
            // SQLite's substr coordinate rules (verified
            // against the oracle, incl. negative lengths: a
            // negative length counts back from the start point),
            // saturating at the i64 bounds.
            if start < 0 {
                start = start.saturating_add(n);
                if start < 0 {
                    len = len.saturating_add(start).max(0);
                    start = 0;
                }
            } else if start > 0 {
                start -= 1;
            } else if len > 0 && v.len() > 2 {
                len -= 1;
            }
            if len < 0 {
                len = len.saturating_neg();
                start = start.saturating_sub(len);
                if start < 0 {
                    len = len.saturating_add(start).max(0);
                    start = 0;
                }
            }
            let end = start.saturating_add(len).min(n);
            // The byte span of units start..end (0 <= start).
            let span = if start >= end {
                None
            } else if blob {
                Some((start as usize, end as usize))
            } else {
                let mut first = None;
                let mut last = 0usize;
                for (idx, (bs, be)) in char_ranges(tb).enumerate() {
                    let idx = idx as i64;
                    if idx >= end {
                        break;
                    }
                    if idx >= start {
                        first.get_or_insert(bs);
                        last = be;
                    }
                }
                first.map(|f| (f, last))
            };
            let mut out = AVec::new();
            if let Some(piece) = span.and_then(|(a, b)| tb.get(a..b)) {
                out.extend_from_slice(piece);
            }
            if blob {
                OwnedValue::Blob(out)
            } else {
                OwnedValue::Text(out)
            }
        }
        ScalarFn::Trim | ScalarFn::Ltrim | ScalarFn::Rtrim => trim_value(f, v),
        ScalarFn::Replace => {
            if v.iter().any(|x| matches!(x, OwnedValue::Null)) {
                return Ok(OwnedValue::Null);
            }
            let (Some(x), Some(y), Some(z)) = (
                to_text(v0),
                v1.and_then(to_text),
                v.get(2).and_then(to_text),
            ) else {
                return Ok(OwnedValue::Null);
            };
            // The pin tests the pattern's first byte for NUL: an
            // empty or NUL-led pattern leaves X as it is (TEXT).
            if matches!(y.as_slice().first(), None | Some(0)) {
                return Ok(OwnedValue::Text(x));
            }
            let mut out = AVec::new();
            let (xb, yb) = (x.as_slice(), y.as_slice());
            let mut i = 0usize;
            while let Some(&c) = xb.get(i) {
                if xb.get(i..i + yb.len()) == Some(yb) {
                    out.extend_from_slice(z.as_slice());
                    i += yb.len();
                } else {
                    out.push(c);
                    i += 1;
                }
            }
            OwnedValue::Text(out)
        }
        ScalarFn::Instr => instr_value(v0, v1.unwrap_or(&OwnedValue::Null)),
        #[cfg(feature = "sql")]
        ScalarFn::Like | ScalarFn::Glob => like_glob::<E>(
            v0,
            v1.unwrap_or(&OwnedValue::Null),
            v.get(2),
            f == ScalarFn::Glob,
            case_like(ctx),
        )?,
        ScalarFn::MinN | ScalarFn::MaxN => {
            if v.iter().any(|x| matches!(x, OwnedValue::Null)) {
                OwnedValue::Null
            } else {
                // v0.16: the first argument's collation decides,
                // and a tie keeps the earlier argument for max()
                // but takes the later one for min() — the pin's
                // `minmaxFunc` (`min(1, 1.0)` is 1.0).
                let coll = args_coll(args);
                let mut best = v0.clone();
                for x in v.get(1..).unwrap_or(&[]) {
                    let ord = crate::record::compare_coll_in(
                        &x.as_value(),
                        &best.as_value(),
                        coll,
                        ctx.enc(),
                    );
                    let take = if f == ScalarFn::MinN {
                        ord != core::cmp::Ordering::Greater
                    } else {
                        ord == core::cmp::Ordering::Greater
                    };
                    if take {
                        best = x.clone();
                    }
                }
                best
            }
        }
        // Handled lazily (`eval_lazy`) or argument-free above.
        _ => return Err(Error::Unsupported),
    })
}

/// Note the message of JSON call `f(vs)`'s error `kind`: the path it
/// could not read, or the function that takes pairs.
#[cfg(all(feature = "json", feature = "error_text"))]
#[inline(never)]
fn note_json(
    notes: &crate::error::Notes,
    f: crate::json::JsonFn,
    vs: &[(OwnedValue, bool)],
    kind: SchemaKind,
) {
    use crate::json::Op;
    let pairs = match f.op {
        Op::Insert => "json_insert",
        Op::Replace => "json_replace",
        Op::ArrayInsert => "json_array_insert",
        Op::Set => "json_set",
        _ => "",
    };
    if kind == SchemaKind::JsonOddArgs {
        notes.say(
            kind.into(),
            None,
            format_args!("{pairs}() needs an odd number of arguments"),
        );
        return;
    }
    let (Some(doc), step) = (vs.first(), if pairs.is_empty() { 1 } else { 2 }) else {
        return;
    };
    let mut calls = vs.get(1..).unwrap_or_default().chunks(step);
    // The first path that fails alone; the only one is not tried.
    let one = calls.len() == 1;
    let bad = calls.find(|c| {
        let mut call = AVec::new();
        call.push(doc.clone());
        for v in c.iter() {
            call.push(v.clone());
        }
        one || matches!(crate::json::eval(f, call.as_slice()), Err(k) if k == kind)
    });
    if let Some((p, _)) = bad.and_then(|c| c.first()) {
        note_json_path(notes, p, kind);
    }
}

/// Note the message of a JSON path's error `kind`.
#[cfg(all(feature = "json", feature = "error_text"))]
pub(crate) fn note_json_path(notes: &crate::error::Notes, path: &OwnedValue, kind: SchemaKind) {
    let what = match kind {
        SchemaKind::JsonBadPath => "bad JSON path",
        SchemaKind::JsonNotArrayElement => "not an array element",
        _ => return,
    };
    let t = to_text(path).unwrap_or_default();
    // (The pin's `%Q`: each quote doubled.)
    let mut q = AVec::new();
    for b in t.iter().take_while(|b| **b != 0) {
        q.push(*b);
        if *b == b'\'' {
            q.push(*b);
        }
    }
    let q = crate::error::Nm(q.as_slice());
    notes.say(kind.into(), None, format_args!("{what}: '{q}'"));
}

/// A JSON function's call (v0.16, `json`): its arguments with
/// their JSON subtype (`eval_json_arg`), then `json::eval`.
#[cfg(feature = "json")]
#[inline(never)]
fn eval_json_call<E>(
    f: crate::json::JsonFn,
    args: &[RExpr],
    ctx: &Ctx<'_>,
) -> Result<(OwnedValue, bool), E> {
    let mut vs: AVec<(OwnedValue, bool)> = AVec::with_capacity(args.len());
    for a in args {
        vs.push(eval_json_arg::<E>(a, ctx)?);
    }
    #[cfg(feature = "utf16")]
    if !f.op.is_each_column() {
        for (i, (v, _)) in vs.as_mut_slice().iter_mut().enumerate() {
            json_arg16(v, |i| f.op.reads_text(i), i, ctx.enc());
        }
    }
    // A `json_each` column reads its call's document.
    if f.op.is_each_column() {
        return crate::json::each_column(f, vs.as_slice(), ctx.env.map(|e| &e.json_docs))
            .map_err(|kind| Error::Schema { kind });
    }
    let r = crate::json::eval(f, vs.as_slice()).map_err(|kind| {
        #[cfg(feature = "error_text")]
        if let Some(env) = ctx.env {
            note_json(&env.notes, f, vs.as_slice(), kind);
        }
        Error::Schema { kind }
    })?;
    // A text result goes through the pin's UTF-8 → UTF-16 conversion
    // (v0.16, `utf16`: a lone surrogate becomes U+FFFD).
    #[cfg(feature = "utf16")]
    if ctx.enc() != crate::record::TextEnc::Utf8
        && let (OwnedValue::Text(t), sub) = &r
        && let Some(n) = crate::utf16::normalize(t.as_slice())
    {
        return Ok((OwnedValue::Text(n), *sub));
    }
    Ok(r)
}

/// A JSON function's argument `i` in a UTF-16 database (v0.16,
/// `utf16`): text reads as the pin's conversion shows it (`view`),
/// and a BLOB that is not JSONB where the function reads text
/// (`reads_text`) decodes from UTF-16, as the pin's
/// `sqlite3_value_text` does (`json_valid(x'7b007d00')` is 1 in
/// UTF-16le).
#[cfg(all(feature = "json", feature = "utf16"))]
pub(crate) fn json_arg16(
    v: &mut OwnedValue,
    reads_text: impl Fn(usize) -> bool,
    i: usize,
    enc: crate::record::TextEnc,
) {
    if enc == crate::record::TextEnc::Utf8 {
        return;
    }
    match &*v {
        OwnedValue::Text(t) => {
            if let Some(x) = crate::utf16::view(t.as_slice()) {
                *v = OwnedValue::Text(x);
            }
        }
        OwnedValue::Blob(b) if reads_text(i) && !crate::json::is_jsonb(b.as_slice()) => {
            *v = OwnedValue::Text(crate::utf16::decode_pin(b.as_slice(), enc));
        }
        _ => {}
    }
}

/// An expression's value and whether it carries the JSON subtype
/// (v0.16, `json`; the pin's `sqlite3_value_subtype`): a JSON
/// function's text result does, and so does a value passed on
/// unchanged by `+x`, COLLATE, CAST to TEXT, CASE, coalesce /
/// ifnull, iif, nullif, the multi-argument min / max and likely /
/// unlikely / likelihood, as on the pin. A JSON aggregate, min / max,
/// a scalar subquery and a FROM subquery's `json_each` value come
/// wrapped by `jsub` (v0.17). Anything else — a column (but a
/// `json_each` value, see `json::Op::EachValue`), any other function,
/// a value read back from a table — does not.
#[cfg(feature = "json")]
fn eval_json_arg<E>(e: &RExpr, ctx: &Ctx<'_>) -> Result<(OwnedValue, bool), E> {
    let plain =
        |x: &RExpr| -> Result<(OwnedValue, bool), E> { Ok((eval_body::<E>(x, ctx)?, false)) };
    match e {
        RExpr::Scalar(ScalarFn::Json(f), args) => eval_json_call::<E>(*f, args.as_slice(), ctx),
        #[cfg(feature = "functions")]
        RExpr::Scalar(ScalarFn::User(f), args) => {
            let (v, sub) = eval_user::<E>(*f, args.as_slice(), ctx)?;
            let json = sub == JSON_SUBTYPE && matches!(v, OwnedValue::Text(_));
            Ok((v, json))
        }
        RExpr::Pos(x) | RExpr::Collate(x, ..) => eval_json_arg::<E>(x, ctx),
        RExpr::Cast(x, Affinity::Text) => {
            let (v, sub) = eval_json_arg::<E>(x, ctx)?;
            Ok(match v {
                OwnedValue::Text(_) => (v, sub),
                #[cfg(feature = "utf16")]
                other => (cast_in(other, Affinity::Text, ctx), false),
                #[cfg(not(feature = "utf16"))]
                other => (cast_value(&other, Affinity::Text), false),
            })
        }
        RExpr::Scalar(ScalarFn::Likely, args) => match args.as_slice().first() {
            Some(a) => eval_json_arg::<E>(a, ctx),
            None => Ok((OwnedValue::Null, false)),
        },
        RExpr::Scalar(ScalarFn::Coalesce, args) => {
            let args = args.as_slice();
            for a in args {
                let r = eval_json_arg::<E>(a, ctx)?;
                if !matches!(r.0, OwnedValue::Null) {
                    return Ok(r);
                }
            }
            Ok((OwnedValue::Null, false))
        }
        RExpr::Scalar(ScalarFn::Iif, args) => {
            let args = args.as_slice();
            let mut i = 0usize;
            while let (Some(c), Some(t)) = (args.get(i), args.get(i + 1)) {
                if cond_body::<E>(c, ctx, true)? {
                    return eval_json_arg::<E>(t, ctx);
                }
                i += 2;
            }
            match args.get(i) {
                Some(o) => eval_json_arg::<E>(o, ctx),
                None => Ok((OwnedValue::Null, false)),
            }
        }
        RExpr::Scalar(ScalarFn::Nullif, args) => {
            let args = args.as_slice();
            let (Some(a), Some(b)) = (args.first(), args.get(1)) else {
                return plain(e);
            };
            let (va, sa) = eval_json_arg::<E>(a, ctx)?;
            let vb = eval_body::<E>(b, ctx)?;
            if !matches!(va, OwnedValue::Null)
                && !matches!(vb, OwnedValue::Null)
                && values_equal_coll(&va, &vb, args_coll(args))
            {
                return Ok((OwnedValue::Null, false));
            }
            Ok((va, sa))
        }
        RExpr::Scalar(f @ (ScalarFn::MinN | ScalarFn::MaxN), args) => {
            let args = args.as_slice();
            let mut vs: AVec<(OwnedValue, bool)> = AVec::with_capacity(args.len());
            for a in args {
                vs.push(eval_json_arg::<E>(a, ctx)?);
            }
            if vs.iter().any(|x| matches!(x.0, OwnedValue::Null)) {
                return Ok((OwnedValue::Null, false));
            }
            let coll = args_coll(args);
            let mut best = 0usize;
            for (k, x) in vs.iter().enumerate().skip(1) {
                let Some(b) = vs.as_slice().get(best) else {
                    break;
                };
                let ord = crate::record::compare_coll_in(
                    &x.0.as_value(),
                    &b.0.as_value(),
                    coll,
                    ctx.enc(),
                );
                let take = if *f == ScalarFn::MinN {
                    ord != core::cmp::Ordering::Greater
                } else {
                    ord == core::cmp::Ordering::Greater
                };
                if take {
                    best = k;
                }
            }
            Ok(vs
                .as_slice()
                .get(best)
                .cloned()
                .unwrap_or((OwnedValue::Null, false)))
        }
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            match base {
                Some(b) => {
                    let bv = eval_body::<E>(b, ctx)?;
                    for (w, t) in whens.iter() {
                        let wv = eval_body::<E>(w, ctx)?;
                        let (bv2, wv2) = adjust_cmp(b, w, bv.clone(), wv);
                        if !matches!(bv2, OwnedValue::Null)
                            && !matches!(wv2, OwnedValue::Null)
                            && values_equal_coll(&bv2, &wv2, binary_coll(b, w))
                        {
                            return eval_json_arg::<E>(t, ctx);
                        }
                    }
                }
                None => {
                    for (w, t) in whens.iter() {
                        if cond_body::<E>(w, ctx, true)? {
                            return eval_json_arg::<E>(t, ctx);
                        }
                    }
                }
            }
            match otherwise {
                Some(o) => eval_json_arg::<E>(o, ctx),
                None => Ok((OwnedValue::Null, false)),
            }
        }
        // A value of the row being written.
        RExpr::Column(i, ..) => plain(e).map(|(v, _)| (v, ctx.rep.subs.has(*i))),
        _ => plain(e),
    }
}

/// Fold one aggregate over a group's rows: evaluate its inputs
/// per row (synchronously; `agg_row` applies its FILTER) and fold
/// the values (`agg::fold`).
fn eval_agg<E>(e: &RExpr, rows: &[RowData], ctx: &Ctx<'_>) -> Result<OwnedValue, E> {
    let Some(p) = agg_parts(e) else {
        return Err(Error::Unsupported);
    };
    let mut arg_rows: AVec<AVec<OwnedValue>> = AVec::new();
    for r in rows {
        let rc = ctx.as_row(r);
        if let Some(vs) = agg_row::<E>(&p, &rc)? {
            arg_rows.push(vs);
        }
    }
    #[cfg(feature = "error_text")]
    if let Some(env) = ctx.env {
        return fold_named(&p, arg_rows, ctx.enc(), env);
    }
    crate::agg::fold::<E>(&p, arg_rows, ctx.enc(), ctx.calls)
}

/// `agg::fold`, whose error names the aggregate (`note_fold`).
#[cfg(feature = "sql")]
#[inline(always)]
#[cfg_attr(not(feature = "error_text"), allow(unused_variables))]
pub(crate) fn fold_named<E>(
    p: &AggParts<'_>,
    rows: AVec<AVec<OwnedValue>>,
    enc: crate::record::TextEnc,
    env: &Env,
) -> Result<OwnedValue, E> {
    let r = crate::agg::fold::<E>(p, rows, enc, env.calls());
    #[cfg(feature = "error_text")]
    if let Err(Error::Schema { kind }) = r {
        note_fold(&env.notes, p.kind, kind);
    }
    r
}

/// Note the pin's message for `kind`, which folding aggregate `agg`
/// raised: the percentile functions name themselves.
#[cfg(feature = "error_text")]
pub(crate) fn note_fold(notes: &crate::error::Notes, agg: AggKind, kind: SchemaKind) {
    let (f, top) = match agg {
        AggKind::Median => ("median", "1.0"),
        AggKind::Percentile => ("percentile", "100.0"),
        AggKind::PercentileCont => ("percentile_cont", "1.0"),
        AggKind::PercentileDisc => ("percentile_disc", "1.0"),
        _ => return,
    };
    let key = crate::error::Key::Schema(kind);
    match kind {
        SchemaKind::PercentileFraction => notes.say(
            key,
            None,
            format_args!("the fraction argument to {f}() is not between 0.0 and {top}"),
        ),
        SchemaKind::PercentileFractionVaries => notes.say(
            key,
            None,
            format_args!("the fraction argument to {f}() is not the same for all input rows"),
        ),
        SchemaKind::PercentileNotNumeric => {
            notes.say(key, None, format_args!("input to {f}() is not numeric"));
        }
        SchemaKind::PercentileInfinite => {
            notes.say(key, None, format_args!("Inf input to {f}()"));
        }
        _ => {}
    }
}

/// Evaluate a resolved expression.
/// `&`, `|`, `<<`, `>>` on two integers (v0.16): the pin's
/// `OP_BitAnd` / `OP_BitOr` / `OP_ShiftLeft` / `OP_ShiftRight`.
/// A negative count shifts the other way; a count of 64 or more
/// leaves 0, or -1 for a negative value shifted right.
#[cfg(feature = "sql")]
fn bit_op(op: BinOp, a: i64, b: i64) -> i64 {
    let mut left = match op {
        BinOp::BitAnd => return a & b,
        BinOp::BitOr => return a | b,
        BinOp::Shl => true,
        _ => false,
    };
    if b == 0 {
        return a;
    }
    let mut n = b;
    if n < 0 {
        left = !left;
        n = if n > -64 { -n } else { 64 };
    }
    if n >= 64 {
        return if a >= 0 || left { 0 } else { -1 };
    }
    // 0 < n < 64 here.
    let n = n as u32;
    if left {
        ((a as u64) << n) as i64
    } else {
        a >> n
    }
}

/// A row-value IN test (v0.16): `x` and every item are
/// `Vector`s of the same size (checked at plan time). An item
/// matches when every element compares equal, each element
/// pair under the comparison affinity of `x`'s element and the
/// LAST item's element — the pin rewrites a row-value IN list
/// as `IN (VALUES ...)`, whose column affinity is its rightmost
/// row's, and an `IN (SELECT ...)` substitutes items that all
/// carry the subquery column's affinity — and the collation of
/// `x`'s element against that same element. The result is 1 on
/// a match, else NULL if some item had a NULL element test and
/// no unequal one, else 0 (negated for NOT IN).
#[cfg(feature = "sql")]
fn in_rows<E>(x: &RExpr, list: &[RExpr], neg: bool, ctx: &Ctx<'_>) -> Result<OwnedValue, E> {
    fn parts(e: &RExpr) -> &[RExpr] {
        match e {
            RExpr::Scalar(ScalarFn::Vector, p) => p.as_slice(),
            _ => &[],
        }
    }
    let xs = parts(x);
    let last = list.last().map(parts).unwrap_or(&[]);
    let mut xv = AVec::new();
    for e in xs {
        xv.push(eval_body::<E>(e, ctx)?);
    }
    let mut any_null = false;
    for item in list {
        let mut row_null = false;
        let mut row_false = false;
        for (j, ie) in parts(item).iter().enumerate() {
            let (Some(xe), Some(src), Some(v)) = (xs.get(j), last.get(j), xv.as_slice().get(j))
            else {
                return Err(row_misused());
            };
            let iv = eval_body::<E>(ie, ctx)?;
            let (a, b) = adjust_set(xe, src, v.clone(), iv);
            if matches!(a, OwnedValue::Null) || matches!(b, OwnedValue::Null) {
                row_null = true;
            } else if compare_coll(&a.as_value(), &b.as_value(), binary_coll(xe, src))
                != core::cmp::Ordering::Equal
            {
                row_false = true;
                break;
            }
        }
        if !row_false {
            if !row_null {
                return Ok(bool_val(!neg));
            }
            any_null = true;
        }
    }
    Ok(if any_null {
        OwnedValue::Null
    } else {
        bool_val(neg)
    })
}

/// `RAISE(kind[, message])` (v0.16, `triggers`): the message as
/// text (NULL is empty) is kept in the connection's `Env`, and the
/// kind's error ends the trigger program.
#[cfg(feature = "triggers")]
fn eval_raise<E>(
    k: crate::sql::ast::RaiseKind,
    args: &[RExpr],
    ctx: &Ctx<'_>,
) -> Result<OwnedValue, E> {
    use crate::sql::ast::RaiseKind;
    let mut msg = AVec::new();
    if let Some(a) = args.first() {
        match eval_body::<E>(a, ctx)? {
            OwnedValue::Null => {}
            v => {
                if let OwnedValue::Text(t) = cast_value(&v, Affinity::Text) {
                    msg = t;
                }
            }
        }
    }
    let kind = match k {
        RaiseKind::Ignore => SchemaKind::RaiseIgnore,
        RaiseKind::Rollback => SchemaKind::RaiseRollback,
        RaiseKind::Abort => SchemaKind::RaiseAbort,
        RaiseKind::Fail => SchemaKind::RaiseFail,
    };
    if let Some(env) = ctx.env {
        #[cfg(feature = "error_text")]
        env.notes.say(
            kind.into(),
            None,
            format_args!("{}", crate::error::Nm(msg.as_slice())),
        );
        *env.raise_msg.borrow_mut() = msg;
    }
    Err(Error::Schema { kind })
}

/// Evaluate `e` against `ctx` for a caller of any storage type.
///
/// With `window`, the window functions evaluate frame offsets for
/// `Error<()>` while the executors evaluate for their storage's error
/// type, which compiled the whole evaluator twice. The evaluator never
/// touches storage, so under `window` its body is compiled once, for
/// `Error<()>`, and its errors are re-typed here (`Storage` cannot
/// occur). The bytecode VM (hidden `vm`, ADR 0005 Stage 2) evaluates
/// for `Error<()>` too, so it takes the same shape (v0.17 `vm_shrink`).
/// Without either there is only one instantiation anyway.
#[cfg(any(feature = "window", feature = "vm"))]
pub fn eval<E>(e: &RExpr, ctx: &Ctx<'_>) -> Result<OwnedValue, E> {
    eval_body::<()>(e, ctx).map_err(|x| x.map_storage(|()| Error::Unsupported))
}

/// `eval`, and whether the value has the JSON subtype.
#[cfg(feature = "json")]
pub(crate) fn eval_sub<E>(e: &RExpr, ctx: &Ctx<'_>) -> Result<(OwnedValue, bool), E> {
    #[cfg(any(feature = "window", feature = "vm"))]
    return eval_json_arg::<()>(e, ctx).map_err(|x| x.map_storage(|()| Error::Unsupported));
    #[cfg(not(any(feature = "window", feature = "vm")))]
    eval_json_arg(e, ctx)
}

/// Evaluate `e` against `ctx` (see the `window` variant above).
#[cfg(not(any(feature = "window", feature = "vm")))]
pub fn eval<E>(e: &RExpr, ctx: &Ctx<'_>) -> Result<OwnedValue, E> {
    eval_body(e, ctx)
}

/// The evaluator's body (see `eval`). Recursive calls, and the
/// evaluator's own helpers (`eval_other`, `scalar_values`, `eval_case`,
/// ...), call the body directly, so under `window` only the
/// executors' entry points pay for `eval`'s re-typing (v0.17 size
/// pass); a caller that wants `Error<()>` (the window functions'
/// frame offsets) calls it directly too.
#[inline(never)]
pub(crate) fn eval_body<E>(e: &RExpr, ctx: &Ctx<'_>) -> Result<OwnedValue, E> {
    Ok(match e {
        RExpr::Literal(v) => v.clone(),
        RExpr::AffLiteral(v, ..) => v.clone(),
        RExpr::Column(i, ..) => ctx
            .row()
            .vals
            .as_slice()
            .get(*i)
            .cloned()
            .unwrap_or(OwnedValue::Null),
        RExpr::Rowid(s) => match ctx.row().rowids.as_slice().get(*s) {
            Some(Some(r)) => OwnedValue::Integer(*r),
            _ => OwnedValue::Null,
        },
        RExpr::Win(..) => return Err(Error::Unsupported),
        RExpr::Raise(kind) => return Err(Error::Schema { kind: *kind }),
        RExpr::Pos(x) => eval_body::<E>(x, ctx)?,
        RExpr::Neg(x) => match to_number(&num_arg(eval_body::<E>(x, ctx)?, ctx)) {
            None => OwnedValue::Null,
            Some(Num::Int(i)) => match i.checked_neg() {
                Some(n) => OwnedValue::Integer(n),
                None => OwnedValue::Real(-(i as f64)),
            },
            Some(Num::Real(r)) => OwnedValue::Real(-r),
        },
        RExpr::Not(x) => match truthy(&eval_body::<E>(x, ctx)?) {
            None => OwnedValue::Null,
            Some(b) => bool_val(!b),
        },
        RExpr::IsNull(x, neg) => {
            let is = matches!(eval_body::<E>(x, ctx)?, OwnedValue::Null);
            bool_val(is != *neg)
        }
        RExpr::Binary(op, l, r) => match op {
            // An integer literal operand decides AND / OR without the
            // other (v0.16 fix, ungated: the pin simplifies `x AND 0`
            // to 0 and `x OR 1` to 1, so `0 AND abs(-9223372036854775808)`
            // is 0 there, not "integer overflow").
            BinOp::And if int_lit(l) == Some(false) || int_lit(r) == Some(false) => bool_val(false),
            BinOp::Or if int_lit(l) == Some(true) || int_lit(r) == Some(true) => bool_val(true),
            BinOp::And => {
                let a = truthy(&eval_body::<E>(l, ctx)?);
                if a == Some(false) && has_raise(r) {
                    return Ok(bool_val(false));
                }
                let b = truthy(&eval_body::<E>(r, ctx)?);
                match (a, b) {
                    (Some(false), _) | (_, Some(false)) => bool_val(false),
                    (Some(true), Some(true)) => bool_val(true),
                    _ => OwnedValue::Null,
                }
            }
            BinOp::Or => {
                let a = truthy(&eval_body::<E>(l, ctx)?);
                if a == Some(true) && has_raise(r) {
                    return Ok(bool_val(true));
                }
                let b = truthy(&eval_body::<E>(r, ctx)?);
                match (a, b) {
                    (Some(true), _) | (_, Some(true)) => bool_val(true),
                    (Some(false), Some(false)) => bool_val(false),
                    _ => OwnedValue::Null,
                }
            }
            BinOp::Eq
            | BinOp::Ne
            | BinOp::Lt
            | BinOp::Le
            | BinOp::Gt
            | BinOp::Ge
            | BinOp::Is
            | BinOp::IsNot => cmp_op::<E>(*op, l, r, ctx)?,
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod | BinOp::Concat => {
                arith::<E>(*op, l, r, ctx)?
            }
            #[cfg(feature = "sql")]
            BinOp::BitAnd | BinOp::BitOr | BinOp::Shl | BinOp::Shr => eval_other::<E>(e, ctx)?,
        },
        #[cfg(feature = "utf16")]
        RExpr::Cast(x, aff) => cast_in(eval_body::<E>(x, ctx)?, *aff, ctx),
        #[cfg(not(feature = "utf16"))]
        RExpr::Cast(x, aff) => cast_value(&eval_body::<E>(x, ctx)?, *aff),
        RExpr::Collate(x, ..) => eval_body::<E>(x, ctx)?,
        // Everything else out of line: this function is on the
        // stack once per level of the expression tree, so its own
        // frame is kept to the common nodes (v0.16: see
        // `Config::max_expr_depth`).
        _ => eval_other::<E>(e, ctx)?,
    })
}

/// `x [NOT] IN (list)` (out of line: see `eval`).
#[inline(never)]
fn eval_in_list<E>(
    x: &RExpr,
    list: &InItems,
    neg: &bool,
    from_sub: &bool,
    ctx: &Ctx<'_>,
) -> Result<OwnedValue, E> {
    Ok({
        let xv = eval_body::<E>(x, ctx)?;
        let mut any_null = matches!(xv, OwnedValue::Null);
        let mut hit = false;
        let coll = in_list_coll(x);
        if !*from_sub {
            let aff = in_list_aff(x);
            if let Some(set) = list.sorted::<E>(aff, coll, ctx)? {
                let xv = apply_cmp_affinity(xv, aff);
                hit = !any_null
                    && set
                        .vals
                        .as_slice()
                        .binary_search_by(|v| compare_coll(&v.as_value(), &xv.as_value(), coll))
                        .is_ok();
                return Ok(in_result(hit, any_null || set.null, *neg));
            }
        }
        for item in list.iter() {
            let iv = eval_body::<E>(item, ctx)?;
            // An IN (SELECT ...) substitution converts both
            // sides by the set's affinity (the item carries
            // the subquery column's; `adjust_set`). A written list converts both sides
            // by the LEFT operand's affinity only, as the
            // pin's OP_Eq / ephemeral-index path does: an
            // operand without affinity converts nothing,
            // whatever the items declare (v0.16, probed:
            // with d no affinity, e INTEGER, f TEXT holding
            // '1'/1/'1', d IN (e) and 1 IN (f) are 0).
            let (a, b) = if *from_sub {
                adjust_set(x, item, xv.clone(), iv)
            } else {
                adjust_in(x, xv.clone(), iv)
            };
            if matches!(a, OwnedValue::Null) || matches!(b, OwnedValue::Null) {
                any_null = true;
                continue;
            }
            if compare_coll(&a.as_value(), &b.as_value(), coll) == core::cmp::Ordering::Equal {
                hit = true;
                break;
            }
        }
        in_result(hit, any_null, *neg)
    })
}

/// An IN test's answer: found, else NULL where a NULL was compared.
fn in_result(hit: bool, null: bool, neg: bool) -> OwnedValue {
    if null && !hit {
        OwnedValue::Null
    } else {
        bool_val(hit != neg)
    }
}

/// A CASE expression (out of line: see `eval`).
#[inline(never)]
fn eval_case<E>(e: &RExpr, ctx: &Ctx<'_>) -> Result<OwnedValue, E> {
    let RExpr::Case {
        base,
        whens,
        otherwise,
    } = e
    else {
        return Err(Error::Unsupported);
    };
    Ok({
        let mut out = OwnedValue::Null;
        let mut done = false;
        match base {
            Some(b) => {
                let bv = eval_body::<E>(b, ctx)?;
                for (w, t) in whens.iter() {
                    let wv = eval_body::<E>(w, ctx)?;
                    // The base form compares like `=`:
                    // comparison affinity applies between
                    // the base and each WHEN operand (v0.8;
                    // oracle-probed `CASE int_col WHEN
                    // text_col`). NULLIF is the exception —
                    // it compares binary, no affinity — and
                    // it does not come through here.
                    let (bv2, wv2) = adjust_cmp(b, w, bv.clone(), wv);
                    if !matches!(bv2, OwnedValue::Null)
                        && !matches!(wv2, OwnedValue::Null)
                        && values_equal_coll(&bv2, &wv2, binary_coll(b, w))
                    {
                        out = eval_body::<E>(t, ctx)?;
                        done = true;
                        break;
                    }
                }
            }
            None => {
                for (w, t) in whens.iter() {
                    if cond_body::<E>(w, ctx, true)? {
                        out = eval_body::<E>(t, ctx)?;
                        done = true;
                        break;
                    }
                }
            }
        }
        if !done && let Some(o) = otherwise {
            out = eval_body::<E>(o, ctx)?;
        }
        out
    })
}

/// Whether condition `e` holds (v0.16 fix, ungated): its value is
/// true, computed as the pin's jump code computes a WHERE / ON /
/// FILTER term or a CASE WHEN / iif condition (`sqlite3ExprIfTrue`
/// / `sqlite3ExprIfFalse`) — AND stops at an operand that is not
/// true, OR at one that is, NOT asks its operand whether it is
/// false (so `NOT (a AND b)` stops at a false `a`), and an operand
/// the answer no longer needs is never evaluated (its errors never
/// surface). The same answer as `truthy(eval(e)) == Some(true)`
/// whenever every operand evaluates. An integer-literal operand
/// keeps `eval`'s simplification (`x AND 0` evaluates nothing).
///
/// A WHERE clause's constant terms are computed once before its
/// rows, as the pin does (`constant_terms_hold`), not here.
pub fn cond<E>(e: &RExpr, ctx: &Ctx<'_>) -> Result<bool, E> {
    cond_is::<E>(e, ctx, true)
}

/// Whether condition `e` is false (NULL is not), with `cond`'s
/// early stops: a CHECK constraint fails exactly when it is (the
/// pin's `sqlite3ExprIfTrue(.., SQLITE_JUMPIFNULL)`).
pub fn cond_false<E>(e: &RExpr, ctx: &Ctx<'_>) -> Result<bool, E> {
    cond_is::<E>(e, ctx, false)
}

/// Whether `e` is `want` (true or false; NULL is neither).
///
/// Like `eval`, compiled once under `window` or `vm` (v0.17 size pass): the
/// evaluator's own conditions (CASE, json, `iif`) run the body for
/// `Error<()>`, and the executors' calls re-type its errors here.
#[cfg(any(feature = "window", feature = "vm"))]
pub(crate) fn cond_is<E>(e: &RExpr, ctx: &Ctx<'_>, want: bool) -> Result<bool, E> {
    cond_body::<()>(e, ctx, want).map_err(|x| x.map_storage(|()| Error::Unsupported))
}

/// Whether `e` is `want` (see the `window` variant above).
#[cfg(not(any(feature = "window", feature = "vm")))]
pub(crate) fn cond_is<E>(e: &RExpr, ctx: &Ctx<'_>, want: bool) -> Result<bool, E> {
    cond_body(e, ctx, want)
}

/// `cond_is`'s body (see `eval`): recursive calls stay in the body.
fn cond_body<E>(e: &RExpr, ctx: &Ctx<'_>, want: bool) -> Result<bool, E> {
    match e {
        RExpr::Binary(op @ (BinOp::And | BinOp::Or), l, r)
            if int_lit(l).is_none() && int_lit(r).is_none() =>
        {
            // AND is false, OR true, as soon as one operand is.
            let decisive = (*op == BinOp::Or) == want;
            let a = cond_body::<E>(l, ctx, want)?;
            if a == decisive {
                return Ok(a);
            }
            cond_body::<E>(r, ctx, want)
        }
        RExpr::Not(x) => cond_body::<E>(x, ctx, !want),
        #[cfg(feature = "utf16")]
        _ => Ok(truthy(&blob_text(eval_body::<E>(e, ctx)?, ctx)) == Some(want)),
        #[cfg(not(feature = "utf16"))]
        _ => Ok(truthy(&eval_body::<E>(e, ctx)?) == Some(want)),
    }
}

/// Whether the constant terms of WHERE clause `filter` (its
/// top-level AND terms that read no column, no subquery and
/// nothing non-deterministic) hold, computed in order before any
/// row is read and stopping at the first that does not — the pin
/// codes them ahead of its loop (`sqlite3WhereBegin`), so their
/// errors surface even over no rows (v0.16 review fix, ungated).
/// False: the clause rejects every row. An UPDATE / DELETE asks
/// this; a SELECT core asks `join_constants_hold`.
pub fn constant_terms_hold<E>(filter: &RExpr, ctx: &Ctx<'_>) -> Result<bool, E> {
    let mut terms: AVec<&RExpr> = AVec::new();
    and_terms(filter, &mut terms);
    for t in terms.iter() {
        if factorable(t) && !cond::<E>(t, ctx)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A constant-propagation binding (`join_constants_hold`): the
/// column's key (`prop_key`), the index of the term defining it,
/// what stands in for the column (the constant, with the column's
/// affinity, as an `AffLiteral`; the constant itself when computing
/// it failed) and the column's affinity.
pub(crate) type ConstBind = (usize, usize, RExpr, Affinity);

/// What stands in for a column: `prop_binds`' `with`.
type Fix<'f> = dyn FnMut(usize, &RExpr, Affinity, Option<Coll>) -> Option<RExpr> + 'f;

/// A column (or a table's rowid: the INTEGER PRIMARY KEY column
/// resolves to it) as a constant-propagation key, with its affinity
/// and collation.
fn prop_key(e: &RExpr) -> Option<(usize, Affinity, Option<Coll>)> {
    match e {
        RExpr::Column(slot, aff, coll) => Some((*slot, *aff, *coll)),
        RExpr::Rowid(s) => Some((usize::MAX - *s, Affinity::Integer, None)),
        _ => None,
    }
}

/// A one-item `x [NOT] IN (c)` that the pin's parser turns into
/// `x = +c` (under NOT): `c` constant as its parser sees it (no
/// column, outer one included, nor subquery, nothing
/// non-deterministic) and `x` no row value. `5 IN (b)` stays an IN
/// (v0.17 review fix: it fixed b).
fn in_one(e: &RExpr) -> Option<(&RExpr, &RExpr)> {
    let RExpr::InList(x, l, _, false) = e else {
        return None;
    };
    #[cfg(feature = "sql")]
    if matches!(&**x, RExpr::Scalar(ScalarFn::Vector, _)) {
        return None;
    }
    match l.as_slice() {
        [c] if factorable(c) && !matches!(c, RExpr::AffLiteral(..)) => Some((&**x, c)),
        _ => None,
    }
}

/// The operands of a term that may fix a column, as the pin's
/// `findConstInWhere` sees them: `=` under BINARY, and a one-item
/// `x IN (c)` without a top-level COLLATE (`in_one`, flagged: only
/// `x` is fixed, and the `+` leaves `c` no affinity).
fn prop_eq(t: &RExpr) -> Option<(&RExpr, &RExpr, bool)> {
    match t {
        RExpr::Binary(BinOp::Eq, l, r) => Some((&**l, &**r, false)),
        RExpr::InList(_, _, false, _) => in_one(t)
            .filter(|(_, c)| !matches!(c, RExpr::Collate(..)))
            .map(|(x, c)| (x, c, true)),
        _ => None,
    }
    .filter(|(l, r, _)| binary_coll(l, r) == Coll::Binary)
}

/// `constant_terms_hold` for a SELECT core: the WHERE clause
/// `filter`, then the ON clause of each inner-joined source (the
/// pin moves those into WHERE; an outer join's ON is tested per
/// row, and so is every ON beside a RIGHT / FULL JOIN, whose
/// unmatched rows a false one still leaves), after the pin's
/// constant propagation (`propagateConstants`):
/// a term `column = constant` (BINARY, the constant of no affinity;
/// the last such term of a column, the pin scanning right to left;
/// the rowid and its alias included; `column IN (constant)` too)
/// stands the constant, with the column's affinity, in for that
/// column in the other terms — as a comparison operand only when
/// the column has BLOB affinity — so `WHERE x = 1 AND (x = 2 OR
/// json('[') IS NULL)` computes its second term up front as well.
/// A constant that fails to compute raises only where a term reads
/// it (v0.17 fix: the rowid, constants other than literals, and
/// IN / BETWEEN / LIKE / CASE / COLLATE / unary-plus operands were
/// left out, so `WHERE a = 5 AND a < 5 AND <failing constant>` over
/// an INTEGER PRIMARY KEY `a` computed the failing term).
pub fn join_constants_hold<E>(
    filter: Option<&RExpr>,
    sources: &[SubSource],
    ctx: &Ctx<'_>,
) -> Result<bool, E> {
    let mut terms: AVec<&RExpr> = AVec::new();
    where_terms(filter, sources, &mut terms);
    let binds = prop_binds(terms.as_slice(), &mut |_, v, aff, coll| {
        Some(
            match match v {
                RExpr::Literal(x) => Ok(x.clone()),
                _ => eval::<E>(v, ctx),
            } {
                Ok(x) => RExpr::AffLiteral(crate::record::apply_affinity(x, aff), Some(aff), coll),
                // It fails again wherever a term reads it.
                Err(_) => v.clone(),
            },
        )
    });
    for (i, t) in terms.iter().enumerate() {
        let mut t2;
        let t: &RExpr = if binds.is_empty() {
            t
        } else {
            t2 = (*t).clone();
            propagate(&mut t2, binds.as_slice(), i, false);
            &t2
        };
        if factorable(t) && !cond::<E>(t, ctx)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The AND terms of the WHERE clause `filter` and of each inner
/// join's ON clause, which the pin moves there; beside a RIGHT JOIN,
/// which keeps every ON clause out of its constant propagation, the
/// WHERE clause's alone. Whether there is one.
fn where_terms<'e>(
    filter: Option<&'e RExpr>,
    sources: &'e [SubSource],
    terms: &mut AVec<&'e RExpr>,
) -> bool {
    if let Some(f) = filter {
        and_terms(f, terms);
    }
    let right_join = sources.iter().any(|s| s.kind.pads_left());
    if !right_join {
        for s in sources {
            if let Some(on) = &s.on
                && !s.kind.pads_right()
            {
                and_terms(on, terms);
            }
        }
    }
    right_join
}

/// The columns the pin's `findConstInWhere` fixes among the AND
/// terms `terms`, each standing in as `with(key, constant,
/// affinity, collation)` (None: not fixed).
fn prop_binds(terms: &[&RExpr], with: &mut Fix<'_>) -> AVec<ConstBind> {
    let mut binds: AVec<ConstBind> = AVec::new();
    if terms.len() > 1 {
        for (i, t) in terms.iter().enumerate().rev() {
            let Some((l, r, one)) = prop_eq(t) else {
                continue;
            };
            for (c, v) in [(r, l), (l, r)].into_iter().skip(usize::from(one)) {
                if let Some((key, aff, coll)) = prop_key(c)
                    && !binds.iter().any(|b| b.0 == key)
                    && !matches!(v, RExpr::AffLiteral(..))
                    && factorable(v)
                    && (one || item_result_affinity(v).is_none())
                    && let Some(w) = with(key, v, aff, coll)
                {
                    binds.push((key, i, w, aff));
                }
            }
        }
    }
    binds
}

/// Constant `v`'s value while a statement is prepared: None if it
/// fails to compute, or calls an application's function, which does not
/// run then.
#[cfg(feature = "sql")]
pub(crate) fn plan_const<E>(v: &RExpr, env: &Env) -> Option<OwnedValue> {
    #[cfg(feature = "functions")]
    if any_scalar(v, &|f| matches!(f, ScalarFn::User(_))) {
        return None;
    }
    eval::<E>(v, &Ctx::of(&RowData::empty()).with(env)).ok()
}

/// Stands the constants a SELECT core's AND terms give its computed
/// subquery columns (`Affinity::None`) in for those columns, as the
/// pin's `propagateConstants` does (v0.17, #112). Over `s.m = 2` the
/// comparison `s.m = t.f` reads the term's 2, not the 2.0 the
/// subquery returned: a TEXT `f` of '2' matches and '2.0' does not.
/// A column of any other affinity compares the same as its constant,
/// so its terms stay as written. A subquery the pin merged first has
/// no columns left to fix (`Merge`): `cur` is the core's own scope,
/// which aggregates or is DISTINCT when `folds`.
#[cfg(feature = "sql")]
#[inline(never)]
pub(crate) fn fix_constants<E>(
    filter: Option<&mut RExpr>,
    sources: &mut [SubSource],
    cur: &ScopeGroup,
    enclosing: &[ScopeGroup],
    folds: bool,
    env: &Env,
) {
    let mut terms: AVec<&RExpr> = AVec::new();
    let right_join = where_terms(filter.as_deref(), sources, &mut terms);
    let binds = prop_binds(terms.as_slice(), &mut |slot, v, aff, coll| {
        if aff != Affinity::None
            || merged_slot(cur, slot, folds, true)
            || enclosing.iter().any(|g| merged_slot(g, slot, false, false))
        {
            return None;
        }
        // (A constant that fails to compute fails in its own term.)
        let x = plan_const::<E>(v, env)?;
        Some(RExpr::AffLiteral(x, Some(aff), coll))
    });
    drop(terms);
    if binds.is_empty() {
        return;
    }
    let mut i = 0;
    if let Some(f) = filter {
        fix_terms(f, binds.as_slice(), &mut i);
    }
    for s in sources {
        if let Some(on) = &mut s.on
            && !right_join
            && !s.kind.pads_right()
        {
            fix_terms(on, binds.as_slice(), &mut i);
        }
    }
}

/// Whether column `slot` is one of a FROM subquery of `g` the pin
/// merged into its reader (one hipp merged too has no slot left).
/// `own`: the core's own scope.
#[cfg(feature = "sql")]
fn merged_slot(g: &ScopeGroup, slot: usize, folds: bool, own: bool) -> bool {
    g.sources.iter().zip(g.offsets.iter()).any(|(d, o)| {
        slot.checked_sub(*o).is_some_and(|i| i < d.columns.len())
            && match d.merge {
                Merge::Never => false,
                Merge::Arms => !folds,
                Merge::Inner => own,
                Merge::Always => true,
            }
    })
}

/// `propagate` over each AND term of `e`; `i` counts them.
#[cfg(feature = "sql")]
fn fix_terms(e: &mut RExpr, binds: &[ConstBind], i: &mut usize) {
    if let RExpr::Binary(BinOp::And, l, r) = e {
        fix_terms(l, binds, i);
        fix_terms(r, binds, i);
    } else {
        propagate(e, binds, *i, false);
        *i += 1;
    }
}

/// The columns the pin's constant propagation fixes over the AND terms
/// `terms` (v0.17, `planner`), for `prop_value`.
#[cfg(feature = "planner")]
pub(crate) fn prop_columns<E>(terms: &[&RExpr], env: &Env) -> AVec<ConstBind> {
    prop_binds(terms, &mut |_, v, aff, coll| {
        Some(match plan_const::<E>(v, env) {
            Some(x) => RExpr::AffLiteral(crate::record::apply_affinity(x, aff), Some(aff), coll),
            None => RExpr::Raise(SchemaKind::UnknownColumn),
        })
    })
}

/// A fixed column's constant, with the column's affinity and collation.
#[cfg(feature = "planner")]
pub(crate) type FixedCol<'b> = (&'b OwnedValue, Affinity, Option<Coll>);

/// What stands for column `e` in term `i` of the terms `binds` came
/// from: its constant with its affinity (`EP_FixedCol`). A BLOB or
/// computed column is fixed only as an `operand` the pin rewrites
/// (`propagateConstantExprRewrite`, see `propagate`). `Err` when the
/// term is not to be rewritten here (a constant not computed).
#[cfg(feature = "planner")]
pub(crate) fn prop_value<'b>(
    binds: &'b [ConstBind],
    i: usize,
    e: &RExpr,
    operand: bool,
) -> core::result::Result<Option<FixedCol<'b>>, ()> {
    let Some((key, ..)) = prop_key(e) else {
        return Ok(None);
    };
    let Some((_, _, with, aff)) = binds.iter().find(|b| b.0 == key && b.1 != i) else {
        return Ok(None);
    };
    match with {
        _ if aff.untyped() && !operand => Ok(None),
        RExpr::AffLiteral(v, _, c) => Ok(Some((v, *aff, *c))),
        _ => Err(()),
    }
}

/// `join_constants_hold`'s rewrite of term `i` (`binds`), in place
/// (the pin's `propagateConstantExprRewrite`): a bound column
/// becomes its constant, unless the term defines it; a BLOB
/// affinity column only as an operand of `=`, `<`, `<=`, `>`, `>=`,
/// IS or a one-item [NOT] IN (`operand`), the right one only when the
/// left one is not of TEXT affinity. Subqueries are left as they
/// are (no constant term holds one).
fn propagate(e: &mut RExpr, binds: &[ConstBind], i: usize, operand: bool) {
    if let Some((key, ..)) = prop_key(e) {
        if let Some((_, def, with, aff)) = binds.iter().find(|b| b.0 == key)
            && *def != i
            && (operand || !aff.untyped())
        {
            *e = with.clone();
        }
        return;
    }
    // `x [NOT] IN (c)` is the pin's `[NOT] x = +c` (`in_one`).
    let one = in_one(e).is_some();
    let mut kids: AVec<(&mut RExpr, bool)> = AVec::new();
    match e {
        RExpr::Binary(
            BinOp::Eq | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::Is,
            l,
            r,
        ) => {
            let text = item_result_affinity(l) == Some(Affinity::Text);
            kids.push((l, true));
            kids.push((r, !text));
        }
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => {
            kids.push((a, false));
            kids.push((b, false));
        }
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => kids.push((a, false)),
        RExpr::InList(x, l, ..) => {
            kids.push((x, one));
            for v in l.as_mut_slice() {
                kids.push((v, false));
            }
        }
        RExpr::Between(x, a, b, _) => {
            kids.push((x, false));
            kids.push((a, false));
            kids.push((b, false));
        }
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            for b in base.iter_mut().chain(otherwise.iter_mut()) {
                kids.push((b, false));
            }
            for (w, t) in whens.as_mut_slice() {
                kids.push((w, false));
                kids.push((t, false));
            }
        }
        RExpr::Scalar(_, args) => {
            for a in args.as_mut_slice() {
                kids.push((a, false));
            }
        }
        _ => {}
    }
    for (k, o) in kids {
        propagate(k, binds, i, o);
    }
}

/// The top-level AND terms of `e`, in order.
pub fn and_terms<'e>(e: &'e RExpr, out: &mut AVec<&'e RExpr>) {
    match e {
        RExpr::Binary(BinOp::And, l, r) => {
            and_terms(l, out);
            and_terms(r, out);
        }
        _ => out.push(e),
    }
}

/// A constant the pin computes once per statement: no column, no
/// subquery, nothing non-deterministic (its `sqlite3ExprIsConstant`).
pub(crate) fn factorable(e: &RExpr) -> bool {
    #[cfg(feature = "sql")]
    if any_scalar(e, &|f| f.nondeterministic()) {
        return false;
    }
    is_constant(e)
}

/// `x >= lo` and `x <= hi` for a BETWEEN, which computes `x` once: it
/// may call an application's function.
#[cfg(feature = "functions")]
fn between_ends<E>(
    x: &RExpr,
    lo: &RExpr,
    hi: &RExpr,
    ctx: &Ctx<'_>,
) -> Result<(OwnedValue, OwnedValue), E> {
    let xv = eval_body::<E>(x, ctx)?;
    let v = eval_body::<E>(lo, ctx)?;
    let ge = cmp_values::<E>(BinOp::Ge, x, lo, xv.clone(), v, ctx.enc())?;
    let v = eval_body::<E>(hi, ctx)?;
    let le = cmp_values::<E>(BinOp::Le, x, hi, xv, v, ctx.enc())?;
    Ok((ge, le))
}

/// The nodes `eval` leaves out of its own frame.
#[inline(never)]
fn eval_other<E>(e: &RExpr, ctx: &Ctx<'_>) -> Result<OwnedValue, E> {
    Ok(match e {
        #[cfg(feature = "sql")]
        RExpr::Binary(op @ (BinOp::BitAnd | BinOp::BitOr | BinOp::Shl | BinOp::Shr), l, r) => {
            let lv = eval_body::<E>(l, ctx)?;
            let rv = eval_body::<E>(r, ctx)?;
            if matches!(lv, OwnedValue::Null) || matches!(rv, OwnedValue::Null) {
                OwnedValue::Null
            } else {
                OwnedValue::Integer(bit_op(*op, int_value(&lv), int_value(&rv)))
            }
        }
        // An empty set is FALSE for IN (TRUE for NOT IN) even
        // when the left operand is NULL (v0.16, pin-probed:
        // `NULL IN (SELECT a FROM empty)` is 0, not NULL — the
        // shape `x IN emptytable` exposed it).
        RExpr::InList(_, list, neg, _) if list.is_empty() => bool_val(*neg),
        #[cfg(feature = "sql")]
        RExpr::InList(x, list, neg, _) if matches!(**x, RExpr::Scalar(ScalarFn::Vector, _)) => {
            in_rows::<E>(x, list.as_slice(), *neg, ctx)?
        }
        RExpr::InList(x, list, neg, from_sub) => eval_in_list::<E>(x, list, neg, from_sub, ctx)?,
        RExpr::Case { .. } => eval_case::<E>(e, ctx)?,
        RExpr::Between(x, lo, hi, neg) => {
            // (Without `functions`, `x` is computed twice, which only a
            // non-deterministic built-in shows: once costs `full` 168 B
            // of the 2 KB it has left.)
            #[cfg(not(feature = "functions"))]
            let ge = cmp_op::<E>(BinOp::Ge, x, lo, ctx)?;
            #[cfg(not(feature = "functions"))]
            let le = cmp_op::<E>(BinOp::Le, x, hi, ctx)?;
            #[cfg(feature = "functions")]
            let (ge, le) = between_ends::<E>(x, lo, hi, ctx)?;
            let r = match (truthy(&ge), truthy(&le)) {
                (Some(false), _) | (_, Some(false)) => bool_val(false),
                (Some(true), Some(true)) => bool_val(true),
                _ => OwnedValue::Null,
            };
            if *neg {
                match r {
                    OwnedValue::Integer(1) => bool_val(false),
                    OwnedValue::Integer(0) => bool_val(true),
                    other => other,
                }
            } else {
                r
            }
        }
        RExpr::Like(x, p, neg) => {
            let xv = eval_body::<E>(x, ctx)?;
            let pv = eval_body::<E>(p, ctx)?;
            #[cfg(feature = "utf16")]
            let (xv, pv) = (text_view(xv, ctx), text_view(pv, ctx));
            match like_glob::<E>(&pv, &xv, None, false, case_like(ctx))? {
                OwnedValue::Integer(m) => bool_val((m != 0) != *neg),
                other => other,
            }
        }
        RExpr::Scalar(f, args) => eval_scalar::<E>(*f, args.as_slice(), ctx)?,
        // An EXISTS result-list term nobody reads.
        RExpr::Agg { marks, .. } if marks.has(AggMarks::INERT) => OwnedValue::Null,
        // An aggregate of an enclosing query that its owner did
        // not substitute: one in a clause that cannot aggregate.
        RExpr::Agg { lvl: 1.., .. } => {
            return Err(Error::Schema {
                kind: SchemaKind::MisusedAggregate,
            });
        }
        RExpr::Agg { .. } => match ctx.rows {
            Some(rows) => eval_agg::<E>(e, rows, ctx)?,
            None => return Err(Error::Unsupported),
        },
        // Subquery nodes are computed by the executor and
        // substituted away before evaluation (v0.6); reaching
        // one here means a path forgot to substitute.
        RExpr::SubScalar(_) | RExpr::SubExists(_) | RExpr::InSub(..) => {
            return Err(Error::Unsupported);
        }
        _ => return Err(Error::Unsupported),
    })
}

/// Evaluate an expression that must be constant (INSERT VALUES):
/// resolve against zero sources (any column reference fails) and
/// evaluate over an empty row.
pub fn eval_const<E>(expr: &Expr, arena: &Arena) -> Result<OwnedValue, E> {
    let sources: [SourceDesc; 0] = [];
    let offsets: [usize; 0] = [];
    let r = resolve::<E>(expr, arena, &sources, &offsets)?;
    if has_agg(&r) {
        return Err(Error::Unsupported);
    }
    let empty = RowData::empty();
    eval::<E>(&r, &Ctx::of(&empty))
}

/// Compare two ORDER BY key values under one term's direction
/// (v0.16): NULLs go first or last as the term says (SQLite's
/// default is NULL-smallest, i.e. first ascending and last
/// descending); any other pair compares by the storage-class
/// ordering, reversed for DESC.
///
/// `enc` is the database's text encoding (the BINARY order of a
/// UTF-16 database is its UTF-16 bytes'; `record::compare_coll_in`).
pub fn order_cmp(
    a: &OwnedValue,
    b: &OwnedValue,
    o: SortOrder,
    enc: crate::record::TextEnc,
) -> core::cmp::Ordering {
    use core::cmp::Ordering;
    match (matches!(a, OwnedValue::Null), matches!(b, OwnedValue::Null)) {
        (true, true) => Ordering::Equal,
        (true, false) => {
            if o.nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (false, true) => {
            if o.nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (false, false) => {
            let c = crate::record::compare_coll_in(&a.as_value(), &b.as_value(), o.coll, enc);
            if o.desc { c.reverse() } else { c }
        }
    }
}

/// Lexicographic ORDER BY comparison of two key rows (v0.16):
/// `order_cmp` per term, first difference wins.
pub fn order_keys_cmp(
    a: &[OwnedValue],
    b: &[OwnedValue],
    dirs: impl Iterator<Item = SortOrder>,
    enc: crate::record::TextEnc,
) -> core::cmp::Ordering {
    for ((x, y), o) in a.iter().zip(b.iter()).zip(dirs) {
        let c = order_cmp(x, y, o, enc);
        if c != core::cmp::Ordering::Equal {
            return c;
        }
    }
    core::cmp::Ordering::Equal
}

/// A LIMIT / OFFSET value as the pin's `OP_MustBeInt` takes it
/// (v0.16): NUMERIC affinity first (`'2'`, `' 2 '`, `'2.0'`,
/// `2.0` become 2), then the value must be an integer — NULL,
/// a blob, non-numeric text, or a real with a fractional part
/// or outside the i64 range is a datatype mismatch.
pub fn limit_int<E>(v: OwnedValue) -> Result<i64, E> {
    match apply_affinity(v, Affinity::Numeric) {
        OwnedValue::Integer(i) => Ok(i),
        _ => Err(Error::Schema {
            kind: SchemaKind::DatatypeMismatch,
        }),
    }
}

/// The left operand's elements of `x IN (SELECT ...)` (one, or a
/// row value's), each with the result column it compares with.
#[cfg(any(feature = "explain", feature = "planner"))]
pub(crate) fn in_pairs<'x>(x: &'x RExpr, p: &'x SubPlan) -> AVec<(&'x RExpr, Option<&'x RExpr>)> {
    let core = p.compound.as_slice().last().map_or(p, |(_, t)| t);
    let items: &[RExpr] = match core.values.as_slice().first() {
        Some(r) if core.items.is_empty() => r.as_slice(),
        _ => core.items.as_slice(),
    };
    let mut out = AVec::new();
    match x {
        RExpr::Scalar(crate::query::ScalarFn::Vector, xs) => {
            for (i, e) in xs.iter().enumerate() {
                out.push((e, items.get(i)));
            }
        }
        _ => out.push((x, items.first())),
    }
    out
}
