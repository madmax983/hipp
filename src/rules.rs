//! Table-definition rules (v0.16, the SQLite-parity push): CHECK
//! constraints, generated columns, STRICT typing, expression
//! DEFAULTs and the wall-clock keywords — everything a table
//! definition asks of a write beyond affinity, NOT NULL and
//! uniqueness. Built only with the v0.4 expression evaluator;
//! without it the parser refuses such tables
//! (`ParseKind::RequiresEvaluator`), so the tiny profile never
//! ignores one.
//!
//! The catalog keeps each rule as SQL text (the inside of a
//! `CHECK (...)` / `AS (...)`, a DEFAULT expression); a write's
//! planner re-parses and resolves it against the table's own
//! single-source scope into a `TableRules`, which the executor
//! applies to every proposed row in the pin's order (probed on
//! the oracle before implementation):
//!
//! 1. NOT NULL on the ordinary columns (OR REPLACE substitutes
//!    defaults here);
//! 2. generated columns, computed in dependency order from the
//!    row as resolved so far (the rowid is already known — an
//!    `INTEGER PRIMARY KEY` reads as the new rowid);
//! 3. NOT NULL on the generated columns (no default exists, so
//!    OR REPLACE cannot resolve one);
//! 4. STRICT column types — an error under every conflict action;
//! 5. CHECK constraints — a NULL result passes; OR IGNORE skips
//!    the row, every other action (OR REPLACE included) errors.
//!
//! Uniqueness / rowid conflicts are considered only after all of
//! that, by the caller.
//!
//! Record layout: a VIRTUAL generated column is absent from the
//! stored record — the record holds the other columns in table
//! order — exactly as in the pin's file format
//! (`sqlite3TableColumnToStorage`), so files interoperate both
//! ways. STORED generated columns are stored in place.

use alloc::boxed::Box;

use crate::arena::{AVec, Arena};
use crate::error::{Error, Nm, Result, SchemaKind, says};
use crate::query::{
    Ctx, RExpr, RefRange, RowData, ScopeGroup, SourceDesc, SubPlan, Subs, expr_refs_range, has_agg,
    resolve_scoped,
};
use crate::record::{Affinity, OwnedValue, Value, apply_affinity, encode_record};
use crate::sql::parser::Limits;
use crate::sql::{ConflictAction, Expr, SelectStmt, eq_ci, parse_expr_text};

/// A STRICT table column's declared type (v0.16, `sql`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrictType {
    /// `INT` or `INTEGER`: integers only (INTEGER affinity first
    /// converts `'12'`, `1.0`, `'1e2'`).
    Int,
    /// `REAL`: reals (integers convert).
    Real,
    /// `TEXT`: text (numbers convert).
    Text,
    /// `BLOB`: blobs only.
    Blob,
    /// `ANY`: any value, stored unconverted (no affinity).
    Any,
}

impl StrictType {
    /// The STRICT type a declared type names, if any of the six
    /// (case-insensitive, the whole declaration).
    pub fn of(decl: &[u8]) -> Option<StrictType> {
        let decl = crate::record::decl_token(decl);
        Some(if eq_ci(decl, b"INT") || eq_ci(decl, b"INTEGER") {
            StrictType::Int
        } else if eq_ci(decl, b"REAL") {
            StrictType::Real
        } else if eq_ci(decl, b"TEXT") {
            StrictType::Text
        } else if eq_ci(decl, b"BLOB") {
            StrictType::Blob
        } else if eq_ci(decl, b"ANY") {
            StrictType::Any
        } else {
            return None;
        })
    }

    /// Whether a value, after the column's affinity conversion,
    /// may be stored in a column of this type. NULL always may
    /// (NOT NULL is its own rule).
    pub fn admits(self, v: &OwnedValue) -> bool {
        matches!(
            (self, v),
            (_, OwnedValue::Null)
                | (StrictType::Any, _)
                | (StrictType::Int, OwnedValue::Integer(_))
                | (
                    StrictType::Real,
                    OwnedValue::Real(_) | OwnedValue::Integer(_)
                )
                | (StrictType::Text, OwnedValue::Text(_))
                | (StrictType::Blob, OwnedValue::Blob(_))
        )
    }
}

/// A table's generated columns, resolved (v0.16).
#[derive(Debug, Clone)]
pub struct GenCols {
    /// Per table column: VIRTUAL generated, i.e. absent from the
    /// stored record.
    pub virt: AVec<bool>,
    /// Every generated column with its expression (resolved
    /// against the table's row: slot = column index, rowid
    /// source 0), in dependency order — a column follows every
    /// generated column it reads.
    pub order: AVec<(usize, RExpr)>,
    /// Column affinities (a computed value takes its column's
    /// affinity, as on the pin).
    pub affs: AVec<Affinity>,
    pub rowid_alias: Option<usize>,
    /// `PRAGMA case_sensitive_like` for this statement (v0.16 fix:
    /// a generated column's LIKE ignored it). Set by the planner.
    #[cfg(feature = "sql")]
    pub case_like: bool,
    /// The connection's application-defined functions (`functions`),
    /// for the expressions that call one. Set by the planner.
    #[cfg(feature = "functions")]
    pub(crate) calls: Option<alloc::rc::Rc<crate::error::Notes>>,
}

impl GenCols {
    /// Whether column `i` is generated (VIRTUAL or STORED).
    pub fn is_gen(&self, i: usize) -> bool {
        self.order.iter().any(|(c, _)| *c == i)
    }

    /// Compute generated columns into a record-form row: all of
    /// them (a write), or only the VIRTUAL ones (a read — STORED
    /// values come from the record).
    pub fn fill<E>(&self, rec: &mut [OwnedValue], rowid: i64, virtual_only: bool) -> Result<(), E> {
        self.fill_subs(rec, rowid, virtual_only, &mut Subs::default())
    }

    /// `fill` for a row whose values `subs` have the JSON subtype, to
    /// which it adds the columns it computes with one.
    pub fn fill_subs<E>(
        &self,
        rec: &mut [OwnedValue],
        rowid: i64,
        virtual_only: bool,
        subs: &mut Subs,
    ) -> Result<(), E> {
        for (ci, e) in self.order.iter() {
            let ci = *ci;
            if virtual_only && !self.virt.as_slice().get(ci).copied().unwrap_or(false) {
                continue;
            }
            let mut rd = eval_row(self.rowid_alias, self.affs.as_slice(), rec, rowid);
            rd.subs = subs.clone();
            let ctx = Ctx::of(&rd);
            #[cfg(feature = "sql")]
            let ctx = ctx.case_like(self.case_like);
            #[cfg(feature = "functions")]
            let ctx = match &self.calls {
                Some(n) => ctx.with_calls(crate::query::Calls::of(n)),
                None => ctx,
            };
            #[cfg(feature = "json")]
            let v = {
                let (v, sub) = crate::query::eval_sub::<E>(e, &ctx)?;
                subs.set(ci, sub);
                v
            };
            #[cfg(not(feature = "json"))]
            let v = crate::query::eval::<E>(e, &ctx)?;
            let aff = self
                .affs
                .as_slice()
                .get(ci)
                .copied()
                .unwrap_or(Affinity::Blob);
            if let Some(slot) = rec.get_mut(ci) {
                *slot = apply_affinity(v, aff);
            }
        }
        Ok(())
    }
}

/// The resolved rules of one table (v0.16). `Default` is a table
/// with none — the common case, for which writes take the
/// pre-v0.16 path unchanged.
#[derive(Debug, Clone, Default)]
pub struct TableRules {
    pub gcols: Option<GenCols>,
    /// CHECK constraints, statement order.
    pub checks: AVec<RExpr>,
    /// STRICT column types, one per column; empty when the table
    /// is not STRICT.
    pub strict: AVec<StrictType>,
    /// The CHECKs (indexes into `checks`) that compare under an
    /// unknown collation (v0.17 review fix, `sql`): a statement that
    /// codes one is refused at prepare (`TableRules::coded`).
    #[cfg(feature = "sql")]
    pub unknown: AVec<usize>,
    /// What the pin's "CHECK constraint failed" names for each of
    /// `checks` (v0.17, #54, `sql`; `session::errname::check_labels`):
    /// its constraint name, else its text. Empty when not worked out
    /// (the message then names none).
    #[cfg(feature = "sql")]
    pub labels: AVec<AVec<u8>>,
    /// Each STRICT column's `table.column` and declared type, which its
    /// type error names (`error_text`).
    #[cfg(feature = "error_text")]
    pub strict_names: AVec<(AVec<u8>, AVec<u8>)>,
}

impl TableRules {
    /// No generated column, CHECK or STRICT typing.
    pub fn is_empty(&self) -> bool {
        self.gcols.is_none() && self.checks.is_empty() && self.strict.is_empty()
    }

    /// The pin's "no such collation sequence" for a write that codes
    /// a CHECK of `unknown` (v0.17 review fix): an INSERT (`changed`
    /// `None`) codes every CHECK, an UPDATE those that read a changed
    /// column (`sqlite3ExprReferencesUpdatedColumn`).
    #[cfg(feature = "sql")]
    pub fn coded<E>(&self, changed: Option<(&[bool], bool)>) -> Result<(), E> {
        let eff = changed.map(|(m, r)| (self.changed_cols(m, r), r));
        for i in self.unknown.iter() {
            let hit = match (&eff, self.checks.as_slice().get(*i)) {
                (Some((m, r)), Some(c)) => reads_any(c, m.as_slice(), *r),
                _ => true,
            };
            if hit {
                return Err(Error::Schema {
                    kind: SchemaKind::UnknownCollation,
                });
            }
        }
        Ok(())
    }

    /// Note the pin's message for `v`, which STRICT column `i` refuses.
    #[cfg(feature = "error_text")]
    fn note_strict(&self, i: usize, v: Option<&OwnedValue>, env: Option<&crate::query::Env>) {
        let (Some(env), Some((name, decl)), Some(v)) =
            (env, self.strict_names.as_slice().get(i), v)
        else {
            return;
        };
        let ty = match v {
            OwnedValue::Null => "NULL",
            OwnedValue::Integer(_) => "INT",
            OwnedValue::Real(_) => "REAL",
            OwnedValue::Text(_) => "TEXT",
            OwnedValue::Blob(_) => "BLOB",
        };
        // (The pin prints its own name of a standard type.)
        let mut decl = copy(crate::record::decl_token(decl.as_slice()));
        decl.as_mut_slice().make_ascii_uppercase();
        let _: Error<()> = says!(
            env.notes,
            StrictTypeViolation,
            "cannot store {ty} value in {} column {}",
            Nm(decl.as_slice()),
            Nm(name.as_slice())
        );
    }

    /// The VIRTUAL-column mask for record encode / decode.
    pub fn virt(&self) -> Option<&[bool]> {
        self.gcols.as_ref().map(|g| g.virt.as_slice())
    }

    /// An UPDATE's effective change set (v0.16): per column, whether
    /// the statement assigns it (`m`) or it is a generated column
    /// computed from an assigned column or, when `rowid` is set, the
    /// rowid. Dependency order makes one pass enough.
    pub fn changed_cols(&self, m: &[bool], rowid: bool) -> AVec<bool> {
        let mut eff: AVec<bool> = AVec::new();
        eff.extend_from_slice(m);
        if let Some(g) = self.gcols.as_ref() {
            for (ci, e) in g.order.iter() {
                let dep = reads_any(e, eff.as_slice(), rowid);
                if let Some(slot) = eff.as_mut_slice().get_mut(*ci) {
                    *slot = *slot || dep;
                }
            }
        }
        eff
    }

    /// Apply the table's rules to one fully-built proposed row
    /// in record form (see the module docs for the order).
    /// `Ok(false)` means OR IGNORE skips the row (a NOT NULL or
    /// CHECK failure); errors are the statement's.
    ///
    /// `changed` is an UPDATE's change set (`None` for an
    /// INSERT): per column, assigned by the statement, plus
    /// whether the rowid is. As on the pin, an UPDATE checks NOT
    /// NULL only on assigned columns (generated ones always) and
    /// evaluates a CHECK only when it reads an assigned column, a
    /// generated column computed from one, or a changed rowid —
    /// probed: rows that violate a CHECK on `b` (written with
    /// `ignore_check_constraints`) update freely while `b` is not
    /// assigned, and fail once `SET b = b` is.
    #[allow(clippy::too_many_arguments)]
    pub fn resolve<E>(
        &self,
        row: &mut [OwnedValue],
        subs: &mut Subs,
        rowid: i64,
        not_null: &[bool],
        defaults: &[OwnedValue],
        affs: &[Affinity],
        rowid_alias: Option<usize>,
        action: ConflictAction,
        #[cfg(feature = "sql")] nn_acts: crate::session::NnActs<'_>,
        changed: Option<(&[bool], bool)>,
        env: Option<&crate::query::Env>,
    ) -> Result<bool, E> {
        let gcols = self.gcols.as_ref();
        let assigned = |i: usize| changed.is_none_or(|(m, _)| m.get(i).copied().unwrap_or(false));
        let mut nn: AVec<bool> = AVec::new();
        for (i, f) in not_null.iter().enumerate() {
            nn.push(*f && !gcols.is_some_and(|g| g.is_gen(i)) && assigned(i));
        }
        if !crate::session::resolve_not_null::<E>(
            row,
            nn.as_slice(),
            defaults,
            affs,
            rowid_alias,
            action,
            #[cfg(feature = "sql")]
            nn_acts,
        )? {
            return Ok(false);
        }
        if let Some(g) = gcols {
            let r = g.fill_subs::<E>(row, rowid, false, subs);
            #[cfg(all(feature = "error_text", feature = "datetime"))]
            if let Err(e) = &r {
                note_impure(e, env, g.order.iter().map(|(_, e)| e), "a generated column");
            }
            r?;
            let mut nn: AVec<bool> = AVec::new();
            for (i, f) in not_null.iter().enumerate() {
                nn.push(*f && g.is_gen(i));
            }
            if !crate::session::resolve_not_null::<E>(
                row,
                nn.as_slice(),
                defaults,
                affs,
                rowid_alias,
                action,
                #[cfg(feature = "sql")]
                nn_acts,
            )? {
                return Ok(false);
            }
        }
        for (i, ty) in self.strict.iter().enumerate() {
            if Some(i) != rowid_alias && !row.get(i).is_none_or(|v| ty.admits(v)) {
                #[cfg(feature = "error_text")]
                self.note_strict(i, row.get(i), env);
                return Err(Error::Schema {
                    kind: SchemaKind::StrictTypeViolation,
                });
            }
        }
        if !self.checks.is_empty() {
            // The effective change set: assigned columns, then
            // generated columns reading any of them (dependency
            // order makes one pass enough).
            let (eff, rowid_changed) = match changed {
                Some((m, r)) => (self.changed_cols(m, r), r),
                None => (AVec::new(), true),
            };
            let mut rd = eval_row(rowid_alias, affs, row, rowid);
            rd.subs = subs.clone();
            // (The index finds the CHECK's label under `sql`.)
            #[cfg_attr(not(feature = "sql"), allow(clippy::unused_enumerate_index))]
            for (_ci, c) in self.checks.iter().enumerate() {
                if changed.is_some() && !reads_any(c, eff.as_slice(), rowid_changed) {
                    continue;
                }
                let ctx = match env {
                    Some(env) => Ctx::of(&rd).with(env),
                    None => Ctx::of(&rd),
                };
                // A CHECK is "pure" for the date and time functions.
                #[cfg(feature = "datetime")]
                let ctx = ctx.pure();
                // AND / OR stop early, as the pin's jump code
                // (`query::cond_false`; v0.16 review fix).
                let failed = crate::query::cond_false::<E>(c, &ctx);
                #[cfg(all(feature = "error_text", feature = "datetime"))]
                if let Err(e) = &failed {
                    note_impure(e, env, core::iter::once(c), "a CHECK constraint");
                }
                if failed? {
                    if action == ConflictAction::Ignore {
                        return Ok(false);
                    }
                    // The pin's message names the constraint (v0.17, #54).
                    #[cfg(feature = "sql")]
                    if let (Some(env), Some(l)) = (env, self.labels.as_slice().get(_ci)) {
                        env.notes.note(
                            SchemaKind::CheckViolation,
                            &[b"CHECK constraint failed: ", l.as_slice()],
                        );
                    }
                    return Err(Error::Schema {
                        kind: SchemaKind::CheckViolation,
                    });
                }
            }
        }
        Ok(true)
    }
}

/// Note the pin's message for `err`, when a date function of `exprs` read
/// the clock in `place`.
#[cfg(all(feature = "error_text", feature = "datetime"))]
pub(crate) fn note_impure<'a, E>(
    err: &Error<E>,
    env: Option<&crate::query::Env>,
    exprs: impl Iterator<Item = &'a RExpr>,
    place: &str,
) {
    let Error::Schema {
        kind: SchemaKind::NonDeterministic,
    } = err
    else {
        return;
    };
    let f = core::cell::Cell::new(None);
    for e in exprs {
        crate::query::any_scalar(e, &|s| {
            if let crate::query::ScalarFn::Date(d) = s
                && f.get().is_none()
            {
                f.set(Some(d));
            }
            false
        });
    }
    if let (Some(env), Some(f)) = (env, f.get()) {
        let _: Error<()> = says!(
            env.notes,
            NonDeterministic,
            "non-deterministic use of {}() in {place}",
            f.name()
        );
    }
}

/// Whether a rule expression over a table row reads any column
/// flagged in `cols`, or the rowid when `rowid` is set.
pub fn reads_any(e: &RExpr, cols: &[bool], rowid: bool) -> bool {
    (rowid
        && expr_refs_range(
            e,
            &RefRange {
                w: (0, 0),
                s: (0, 1),
            },
        ))
        || cols.iter().enumerate().any(|(i, c)| {
            *c && expr_refs_range(
                e,
                &RefRange {
                    w: (i, i.saturating_add(1)),
                    s: (0, 0),
                },
            )
        })
}

/// The evaluation row for one table row in record form: the
/// rowid-alias column reads as the rowid and REAL columns force
/// reals, exactly as the query executor builds its rows (§5.5).
pub fn eval_row(
    rowid_alias: Option<usize>,
    affs: &[Affinity],
    rec: &[OwnedValue],
    rowid: i64,
) -> RowData {
    let mut vals = AVec::new();
    for (i, r) in rec.iter().enumerate() {
        let mut v = if Some(i) == rowid_alias {
            OwnedValue::Integer(rowid)
        } else {
            r.clone()
        };
        if affs.get(i) == Some(&Affinity::Real)
            && let OwnedValue::Integer(x) = v
        {
            v = OwnedValue::Real(x as f64);
        }
        vals.push(v);
    }
    let mut rowids = AVec::new();
    rowids.push(Some(rowid));
    RowData {
        vals,
        rowids,
        subs: Subs::default(),
    }
}

/// `eval_row`'s values built in place from an owned record (the
/// read path keeps only the values): no second list, no `rowids`
/// list, no copy of a text or blob value.
pub fn eval_vals(
    rowid_alias: Option<usize>,
    affs: &[Affinity],
    mut rec: AVec<OwnedValue>,
    rowid: i64,
) -> AVec<OwnedValue> {
    for (i, v) in rec.as_mut_slice().iter_mut().enumerate() {
        if Some(i) == rowid_alias {
            *v = OwnedValue::Integer(rowid);
        }
        if affs.get(i) == Some(&Affinity::Real)
            && let OwnedValue::Integer(x) = *v
        {
            *v = OwnedValue::Real(x as f64);
        }
    }
    rec
}

/// Decode a stored record into record form: one value per table
/// column, in table order; a missing trailing field (a column
/// added by ALTER TABLE) takes its default; a VIRTUAL column
/// (`virt`) is not in the record and reads as NULL here — the
/// caller computes it (`GenCols::fill`).
pub fn decode_rec<E>(
    payload: &[u8],
    ncols: usize,
    defaults: &[OwnedValue],
    virt: Option<&[bool]>,
) -> Result<AVec<OwnedValue>, E> {
    let is_virt = |i: usize| virt.is_some_and(|m| m.get(i).copied().unwrap_or(false));
    // Each stored field goes straight to the next stored column (no
    // borrowed list first); a field past the last is not ours.
    let mut out: AVec<OwnedValue> = AVec::new();
    crate::record::decode_record_each::<E>(payload, ncols, &mut |v| {
        while out.len() < ncols && is_virt(out.len()) {
            out.push(OwnedValue::Null);
        }
        if out.len() < ncols {
            out.push(OwnedValue::from_value(v));
        }
    })?;
    while out.len() < ncols {
        let i = out.len();
        out.push(if is_virt(i) {
            OwnedValue::Null
        } else {
            defaults.get(i).cloned().unwrap_or(OwnedValue::Null)
        });
    }
    Ok(out)
}

/// Encode a record-form row as its stored record: the rowid
/// alias column's field is NULL (the rowid carries it) and VIRTUAL
/// columns are left out.
pub fn encode_rec(
    rec: &[OwnedValue],
    rowid_alias: Option<usize>,
    virt: Option<&[bool]>,
) -> AVec<u8> {
    let mut vals: AVec<Value<'_>> = AVec::new();
    for (i, v) in rec.iter().enumerate() {
        if virt.is_some_and(|m| m.get(i).copied().unwrap_or(false)) {
            continue;
        }
        if Some(i) == rowid_alias {
            vals.push(Value::Null);
        } else {
            vals.push(v.as_value());
        }
    }
    let mut out = AVec::new();
    encode_record(vals.as_slice(), &mut out);
    out
}

/// One column of a table definition, as the rule planner needs
/// it (v0.16): built from the catalog for writes, from the AST
/// for CREATE TABLE validation.
#[derive(Debug, Clone, Copy)]
pub struct ColSpec<'a> {
    pub name: &'a [u8],
    pub affinity: Affinity,
    /// Declared type text (STRICT validation).
    pub decl: &'a [u8],
    /// Generation expression text, for a generated column.
    pub gen_text: Option<&'a [u8]>,
    /// A STORED generated column.
    pub stored: bool,
    /// The column's collating sequence (v0.16): CHECK and
    /// generation expressions compare by it.
    pub coll: crate::record::Coll,
}

/// Note where the first qualified name of `e` is, which `place` has not.
#[cfg(feature = "error_text")]
pub(crate) fn note_dot(e: &Expr, arena: &Arena, kind: SchemaKind, place: &str) {
    let mut at = None;
    expr_any(e, &mut |x| {
        if let Expr::Column {
            table: Some(t),
            schema,
            ..
        } = x
        {
            at = Some(crate::sql::handle_bytes(arena, schema.unwrap_or(*t)));
        }
        at.is_some()
    });
    arena.say(
        crate::error::Key::Schema(kind),
        at,
        format_args!("the \".\" operator prohibited in {place}"),
    );
}

/// Note the pin's message for a subquery in `e`, when it holds one
/// (`x IN (SELECT ...)` has a place: its left side's).
#[cfg(feature = "error_text")]
pub(crate) fn note_subquery(e: &Expr, arena: &Arena, kind: SchemaKind, place: &str) {
    if expr_any(e, &mut |x| {
        matches!(
            x,
            Expr::ScalarSubquery(_) | Expr::ExistsSubquery(_) | Expr::InSubquery(..)
        )
    }) {
        let mut at = None;
        if let Expr::InSubquery(x, ..) = e
            && let Expr::Column { table, name, .. } = &**x
        {
            at = Some(crate::sql::handle_bytes(arena, table.unwrap_or(*name)));
        }
        arena.say(
            crate::error::Key::Schema(kind),
            at,
            format_args!("subqueries prohibited in {place}"),
        );
    }
}

/// Note where `e` calls a function that is not deterministic, which
/// `place` may not.
#[cfg(feature = "error_text")]
pub(crate) fn note_nondet(e: &Expr, arena: &Arena, place: &str) {
    arena.say(
        crate::error::Key::Schema(SchemaKind::NonDeterministic),
        crate::query::nondet_name(e, arena),
        format_args!("non-deterministic functions prohibited in {place}"),
    );
}

fn subquery_refused<E>(
    kind: SchemaKind,
) -> impl FnMut(&SelectStmt, &ScopeGroup, &[ScopeGroup]) -> Result<SubPlan, E> {
    move |_: &SelectStmt, _: &ScopeGroup, _: &[ScopeGroup]| Err(Error::Schema { kind })
}

fn copy(b: &[u8]) -> AVec<u8> {
    let mut v = AVec::new();
    v.extend_from_slice(b);
    v
}

/// Re-parse one stored rule text into `arena`. The text is copied
/// first: it may live in `arena` itself (CREATE TABLE validation).
pub(crate) fn parse_rule<E>(text: &[u8], arena: &Arena, lim: Limits) -> Result<Expr, E> {
    // (Its names keep their places in the statement: `error::Notes`.)
    #[cfg(feature = "error_text")]
    if arena.holds(text) {
        #[cfg(feature = "functions")]
        if let Some(n) = arena.functions() {
            n.set_rule(text);
        }
        return parse_expr_text::<E>(text, arena, lim);
    }
    let owned = copy(text);
    parse_expr_text::<E>(owned.as_slice(), arena, lim)
}

/// Resolve a table's rules (v0.16): STRICT types, generated
/// columns (validated and ordered), CHECK constraints — with the
/// pin's definition-time errors, so CREATE TABLE refuses what the
/// pin refuses. `has_rowid` is false for a WITHOUT ROWID table (a
/// CHECK may not read its rowid).
#[allow(clippy::too_many_arguments)]
pub fn plan_rules<E>(
    arena: &Arena,
    lim: Limits,
    tname: &[u8],
    cols: &[ColSpec<'_>],
    rowid_alias: Option<usize>,
    checks: &[&[u8]],
    strict: bool,
    has_rowid: bool,
) -> Result<TableRules, E> {
    let mut rules = TableRules::default();
    if strict {
        #[cfg(feature = "error_text")]
        for c in cols.iter() {
            let mut n = copy(tname);
            n.push(b'.');
            n.extend_from_slice(c.name);
            rules.strict_names.push((n, copy(c.decl)));
        }
        for c in cols.iter() {
            match StrictType::of(c.decl) {
                Some(t) => rules.strict.push(t),
                None if c.decl.is_empty() => {
                    return Err(says!(
                        arena,
                        StrictColumnType,
                        "missing datatype for {}.{}",
                        Nm(tname),
                        Nm(c.name)
                    ));
                }
                None => {
                    return Err(says!(
                        arena,
                        StrictColumnType,
                        "unknown datatype for {}.{}: \"{}\"",
                        Nm(tname),
                        Nm(c.name),
                        Nm(c.decl)
                    ));
                }
            }
        }
    }
    let mut descs: AVec<(AVec<u8>, Affinity)> = AVec::new();
    let mut affs = AVec::new();
    let mut colls = AVec::new();
    for c in cols.iter() {
        descs.push((copy(c.name), c.affinity));
        affs.push(c.affinity);
        colls.push(c.coll);
    }
    let mut offsets = AVec::new();
    offsets.push(0);
    if cols.iter().any(|c| c.gen_text.is_some()) {
        if cols.iter().all(|c| c.gen_text.is_some()) {
            return Err(says!(
                arena,
                InvalidGeneratedColumn,
                "must have at least one non-generated column"
            ));
        }
        // The pin's generated-column scope: the table's columns
        // by bare name only — no `rowid` (a rowid alias column
        // still reads the rowid) and no qualifier ("the '.'
        // operator prohibited"), so the source carries an empty
        // qualifier no written reference can match.
        let mut srcs = AVec::new();
        let mut src = SourceDesc::new(AVec::new(), descs.clone(), rowid_alias, false);
        src.colls = colls.clone();
        srcs.push(src);
        let cur = ScopeGroup::new(srcs, offsets.clone(), 0);
        let mut pending: AVec<(usize, RExpr)> = AVec::new();
        let mut virt = AVec::new();
        for (i, c) in cols.iter().enumerate() {
            virt.push(c.gen_text.is_some() && !c.stored);
            let Some(text) = c.gen_text else { continue };
            let e = parse_rule::<E>(text, arena, lim)?;
            if expr_any(&e, &mut |x| {
                matches!(x, Expr::Column { table: Some(_), .. })
            }) {
                #[cfg(feature = "error_text")]
                note_dot(
                    &e,
                    arena,
                    SchemaKind::InvalidGeneratedColumn,
                    "generated columns",
                );
                return Err(Error::Schema {
                    kind: SchemaKind::InvalidGeneratedColumn,
                });
            }
            #[cfg(feature = "error_text")]
            note_subquery(
                &e,
                arena,
                SchemaKind::SubqueryInConstraint,
                "generated columns",
            );
            let mut planner = subquery_refused::<E>(SchemaKind::SubqueryInConstraint);
            let r = resolve_scoped::<E>(&e, arena, &cur, &[], &mut planner)?;
            if has_agg(&r) {
                return Err(crate::query::agg_misuse(arena, &e, &[], false));
            }
            #[cfg(feature = "sql")]
            if crate::query::any_scalar(&r, &crate::query::ScalarFn::varies_in_schema) {
                #[cfg(feature = "error_text")]
                note_nondet(&e, arena, "generated columns");
                return Err(Error::Schema {
                    kind: SchemaKind::NonDeterministic,
                });
            }
            pending.push((i, r));
        }
        // Dependency order (iterative, so no recursion depth on
        // SQL-derived data): repeatedly emit every pending column
        // whose generated inputs are all emitted; a pass that
        // emits nothing is a loop (self-reference included).
        let mut order: AVec<(usize, RExpr)> = AVec::new();
        while !pending.is_empty() {
            let mut next: AVec<(usize, RExpr)> = AVec::new();
            let mut progressed = false;
            for (ci, e) in pending.iter() {
                let blocked = pending.iter().any(|(cj, _)| {
                    expr_refs_range(
                        e,
                        &RefRange {
                            w: (*cj, cj.saturating_add(1)),
                            s: (0, 0),
                        },
                    )
                }) || next.iter().any(|(cj, _)| {
                    expr_refs_range(
                        e,
                        &RefRange {
                            w: (*cj, cj.saturating_add(1)),
                            s: (0, 0),
                        },
                    )
                });
                if blocked {
                    next.push((*ci, e.clone()));
                } else {
                    order.push((*ci, e.clone()));
                    progressed = true;
                }
            }
            if !progressed {
                // (The pin names the last column still to compute.)
                let last = next.as_slice().last().and_then(|(i, _)| cols.get(*i));
                return Err(says!(
                    arena,
                    GeneratedColumnLoop,
                    "generated column loop on \"{}\"",
                    Nm(last.map_or(b"", |c| c.name))
                ));
            }
            pending = next;
        }
        rules.gcols = Some(GenCols {
            virt,
            order,
            affs: affs.clone(),
            rowid_alias,
            #[cfg(feature = "sql")]
            case_like: false,
            #[cfg(feature = "functions")]
            calls: None,
        });
    }
    if !checks.is_empty() {
        let mut srcs = AVec::new();
        // A CHECK reads the rowid, except a WITHOUT ROWID table's
        // (v0.16; the pin's "no such column: rowid").
        let mut src = SourceDesc::new(copy(tname), descs, rowid_alias, has_rowid);
        src.colls = colls;
        // A three-part name's schema part is ignored in a CHECK, as
        // on the pin (v0.16 review fix: `temp.t.a` on a main table,
        // or `bogus.t.a`, was refused).
        #[cfg(feature = "sql")]
        {
            src.db = crate::query::DB_ANY;
        }
        srcs.push(src);
        let cur = ScopeGroup::new(srcs, offsets, 0);
        for text in checks.iter() {
            let e = parse_rule::<E>(text, arena, lim)?;
            #[cfg(feature = "error_text")]
            note_subquery(
                &e,
                arena,
                SchemaKind::SubqueryInConstraint,
                "CHECK constraints",
            );
            let mut planner = subquery_refused::<E>(SchemaKind::SubqueryInConstraint);
            #[cfg(feature = "sql")]
            let r = {
                let r = crate::query::resolve_lazy::<E>(&e, arena, &cur, &mut planner)?;
                if crate::query::coll_misses(&r) {
                    rules.unknown.push(rules.checks.len());
                }
                r
            };
            #[cfg(not(feature = "sql"))]
            let r = resolve_scoped::<E>(&e, arena, &cur, &[], &mut planner)?;
            if has_agg(&r) {
                return Err(crate::query::agg_misuse(arena, &e, &[], false));
            }
            rules.checks.push(r);
        }
    }
    Ok(rules)
}

/// Validate a CREATE TABLE definition against the pin's
/// definition-time rules (v0.16) and return its resolved rules:
/// a generated column takes no DEFAULT and is no PRIMARY KEY
/// column, an expression DEFAULT is constant, and every CHECK /
/// generation expression resolves (see `plan_rules`). ALTER TABLE
/// ADD COLUMN validates the rewritten definition the same way.
#[allow(clippy::too_many_arguments)]
pub fn validate_def<E>(
    arena: &Arena,
    lim: Limits,
    tname: &[u8],
    columns: &[crate::sql::ColumnDef],
    pk_columns: &[crate::arena::ABytes],
    checks: &[crate::arena::ABytes],
    strict: bool,
    has_rowid: bool,
    lazy: bool,
) -> Result<TableRules, E> {
    use crate::sql::handle_bytes;
    let _ = lazy;
    let mut specs: AVec<ColSpec<'_>> = AVec::new();
    let mut alias = None;
    for (i, c) in columns.iter().enumerate() {
        if c.generated
            && (c.default.is_some() || c.default_expr.is_some() || c.primary_key || c.pk_desc)
        {
            return Err(if c.primary_key || c.pk_desc {
                says!(
                    arena,
                    InvalidGeneratedColumn,
                    "generated columns cannot be part of the PRIMARY KEY"
                )
            } else {
                // (With a DEFAULT: the parser noted which came first.)
                Error::Schema {
                    kind: SchemaKind::InvalidGeneratedColumn,
                }
            });
        }
        if let Some(h) = c.default_expr {
            let r = check_default_const::<E>(handle_bytes(arena, h), arena, lim);
            #[cfg(feature = "error_text")]
            if let Err(Error::Schema {
                kind: SchemaKind::NotConstantDefault,
            }) = r
            {
                let _: Error<E> = says!(
                    arena,
                    NotConstantDefault,
                    "default value of column [{}] is not constant",
                    Nm(handle_bytes(arena, c.name))
                );
            }
            r?;
        }
        let decl = handle_bytes(arena, c.decl);
        let name = handle_bytes(arena, c.name);
        if pk_columns.len() == 1
            && has_rowid
            && eq_ci(name, handle_bytes(arena, pk_columns[0]))
            && !c.pk_desc
            && eq_ci(crate::record::decl_token(decl), b"INTEGER")
        {
            alias = Some(i);
        }
        let mut affinity = crate::record::affinity_of(decl);
        if strict && eq_ci(crate::record::decl_token(decl), b"ANY") {
            affinity = Affinity::Blob;
        }
        specs.push(ColSpec {
            name,
            affinity,
            decl,
            gen_text: c.gen_expr.map(|h| handle_bytes(arena, h)),
            stored: c.stored,
            coll: c.coll.unwrap_or_default(),
        });
    }
    let mut texts: AVec<&[u8]> = AVec::new();
    for h in checks.iter() {
        // A CHECK holding RAISE() is accepted when the table is
        // created (v0.16, `triggers`): the pin refuses it only where
        // it is resolved, when a row is written.
        // (Not `lazy`: an ADD COLUMN that verifies the rows codes every
        // CHECK at once, v0.17 review fix.)
        #[cfg(feature = "triggers")]
        if lazy
            && parse_rule::<E>(handle_bytes(arena, *h), arena, lim)
                .is_ok_and(|e| expr_any(&e, &mut |x| matches!(x, Expr::Raise(..))))
        {
            continue;
        }
        texts.push(handle_bytes(arena, *h));
    }
    let rules = plan_rules::<E>(
        arena,
        lim,
        tname,
        specs.as_slice(),
        alias,
        texts.as_slice(),
        strict,
        has_rowid,
    )?;
    // So is one comparing under an unknown collation (v0.17): the pin
    // looks it up only when a write codes the check.
    #[cfg(feature = "sql")]
    if !lazy {
        rules.coded::<E>(None)?;
    }
    Ok(rules)
}

/// Whether a generated column of `columns` calls LIKE — the
/// operator or `like()` (v0.16): once `PRAGMA case_sensitive_like`
/// has been set on a connection, the pin re-registers `like()` as
/// non-deterministic, so CREATE TABLE / ALTER TABLE ADD COLUMN
/// refuse such a column ("non-deterministic functions prohibited
/// in generated columns").
#[cfg(feature = "sql")]
pub fn gen_uses_like<E>(
    arena: &Arena,
    lim: Limits,
    columns: &[crate::sql::ColumnDef],
) -> Result<bool, E> {
    use crate::sql::handle_bytes;
    for c in columns.iter() {
        let Some(h) = c.gen_expr else { continue };
        let e = parse_rule::<E>(handle_bytes(arena, h), arena, lim)?;
        if expr_any(&e, &mut |x| match x {
            Expr::Like(..) => true,
            Expr::Func { name, .. } => eq_ci(handle_bytes(arena, *name), b"like"),
            _ => false,
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `f` holds for any node of `e` (pre-order; subquery
/// bodies are not entered — the subquery node itself is visited).
/// The walk follows the expression's own nesting, which the
/// parser bounds (`sql::parser::Limits`).
pub fn expr_any(e: &Expr, f: &mut dyn FnMut(&Expr) -> bool) -> bool {
    if f(e) {
        return true;
    }
    match e {
        Expr::Literal(_)
        | Expr::HexTooBig(..)
        | Expr::Column { .. }
        | Expr::ScalarSubquery(_)
        | Expr::ExistsSubquery(_) => false,
        #[cfg(feature = "params")]
        Expr::Param(..) => false,
        #[cfg(any(feature = "triggers", feature = "foreign_keys", feature = "planner"))]
        Expr::TrigValue(..) => false,
        #[cfg(feature = "triggers")]
        Expr::Raise(_, None, _) => false,
        #[cfg(feature = "triggers")]
        Expr::Raise(_, Some(a), _) => expr_any(a, f),
        Expr::Binary(_, a, b) | Expr::Like(a, b, _) => expr_any(a, f) || expr_any(b, f),
        Expr::Neg(a) | Expr::Pos(a) | Expr::Not(a) | Expr::IsNull(a, _) | Expr::Cast(a, _) => {
            expr_any(a, f)
        }
        #[cfg(feature = "sql")]
        Expr::Collate(a, ..) | Expr::BitNot(a) | Expr::RowItem(a, ..) => expr_any(a, f),
        #[cfg(feature = "sql")]
        Expr::Vector(l) => l.iter().any(|x| expr_any(x, f)),
        Expr::InSubquery(a, _, _) => expr_any(a, f),
        Expr::InList(a, l, _) => expr_any(a, f) || l.iter().any(|x| expr_any(x, f)),
        Expr::Between(a, b, c, _) => expr_any(a, f) || expr_any(b, f) || expr_any(c, f),
        Expr::Case {
            base,
            whens,
            otherwise,
        } => {
            base.as_ref().is_some_and(|b| expr_any(b, f))
                || whens.iter().any(|(w, t)| expr_any(w, f) || expr_any(t, f))
                || otherwise.as_ref().is_some_and(|o| expr_any(o, f))
        }
        Expr::Func {
            args,
            #[cfg(feature = "sql")]
            clause,
            ..
        } => {
            #[cfg(feature = "sql")]
            if let Some(c) = clause
                && (c.order_by.iter().any(|(x, _)| expr_any(x, f))
                    || c.filter.as_ref().is_some_and(|x| expr_any(x, f)))
            {
                return true;
            }
            args.iter().any(|x| expr_any(x, f))
        }
    }
}

/// Whether a stored rule text holds a too-big hex literal
/// (`Expr::HexTooBig`, v0.16 review fix): CREATE TABLE leaves
/// such a CHECK to the statements that evaluate it.
pub fn has_big_hex<E>(text: &[u8], arena: &Arena, lim: Limits) -> Result<bool, E> {
    let e = parse_rule::<E>(text, arena, lim)?;
    Ok(expr_any(&e, &mut |x| matches!(x, Expr::HexTooBig(..))))
}

/// The wall-clock pseudo-columns a DEFAULT expression resolves
/// the CURRENT_TIME / CURRENT_DATE / CURRENT_TIMESTAMP keywords
/// as (without the `datetime` leaf, which evaluates them as
/// functions). The keyword parses as a call; its column name
/// starts with a NUL, which no real (or quoted) column name holds,
/// so a table's own "current_date" column never stands in for it
/// (v0.16 fix).
const CTIME: [&[u8]; 3] = [b"\0current_time", b"\0current_date", b"\0current_timestamp"];

/// The pseudo-column a wall-clock keyword (a call of no
/// arguments named `current_time`, ...) reads (v0.16).
#[cfg(not(feature = "datetime"))]
pub fn ctime_column(name: &[u8]) -> Option<&'static [u8]> {
    CTIME
        .iter()
        .find(|c| c.get(1..).is_some_and(|n| eq_ci(n, name)))
        .copied()
}

/// CREATE TABLE's DEFAULT check (v0.16; the pin's "default value
/// of column is not constant"): no column reference other than
/// the clock keywords, no subquery. Function names are NOT
/// checked — the pin defers an unknown function to the INSERT
/// that needs the default.
pub fn check_default_const<E>(text: &[u8], arena: &Arena, lim: Limits) -> Result<(), E> {
    let e = parse_rule::<E>(text, arena, lim)?;
    // The clock keywords parse as calls (v0.16): any column
    // reference is one to a table.
    let bad = expr_any(&e, &mut |x| match x {
        Expr::Column { .. }
        | Expr::ScalarSubquery(_)
        | Expr::ExistsSubquery(_)
        | Expr::InSubquery(..) => true,
        // A window call (the pin's `exprNodeIsConstant` refuses
        // any EP_WinFunc node; v0.16 review fix: such a default
        // left a schema the pin cannot load).
        #[cfg(feature = "window")]
        Expr::Func {
            clause: Some(c), ..
        } => c.over.is_some(),
        _ => false,
    });
    if bad {
        return Err(Error::Schema {
            kind: SchemaKind::NotConstantDefault,
        });
    }
    Ok(())
}

/// What a row stored before the column was added reads for its DEFAULT
/// `text` (the pin's `sqlite3ValueFromExpr`): a literal, possibly signed
/// (`-'3'`, `-x'01'`, `-NULL`) or CAST. `None` for an operator, a
/// function or a clock keyword, which ALTER TABLE ADD COLUMN refuses
/// ("Cannot add a column with non-constant default").
///
/// An INSERT refuses a hex literal that is too big; here it is its text
/// (v0.17, `alter_constraints`: ADD COLUMN refused it, and still does
/// without the leaf).
pub fn old_row_default<E>(
    text: &[u8],
    arena: &Arena,
    lim: Limits,
) -> Result<Option<OwnedValue>, E> {
    let mut e = parse_rule::<E>(text, arena, lim)?;
    let mut p = &mut e;
    while let Expr::Neg(a) | Expr::Pos(a) | Expr::Cast(a, _) = p {
        p = &mut **a;
    }
    #[cfg(feature = "alter_constraints")]
    if let Expr::HexTooBig(at, ..) = p {
        let mut digits = AVec::new();
        for c in text.get(*at..).unwrap_or(&[]) {
            match c {
                b'_' => {}
                c if c.is_ascii_alphanumeric() => digits.push(*c),
                _ => break,
            }
        }
        // (No digits there: `-0x8000000000000000`, one node.)
        *p = Expr::Literal(if digits.is_empty() {
            crate::sql::Literal::Real(-(i64::MIN as f64))
        } else {
            crate::sql::Literal::Text(arena.alloc_copy_handle(digits.as_slice())?)
        });
    }
    if !matches!(p, Expr::Literal(_)) {
        return Ok(None);
    }
    let (r, row) = resolve_default::<E>(&e, arena, &mut Clock::new(None))?;
    Ok(Some(eval_prepared_default::<E>(&r, &row, None)?.0))
}

/// Whether a value has the JSON subtype.
#[cfg(feature = "json")]
pub type IsJson = bool;
/// Whether a value has the JSON subtype (none does without `json`).
#[cfg(not(feature = "json"))]
pub type IsJson = ();

/// Evaluate an expression DEFAULT for one statement (v0.16): the
/// expression resolves against the clock pseudo-columns only; the
/// clock is read (once) only when the expression names one, and
/// is `Error::NoClock` without a `Config::clock`. An unknown
/// function or an aggregate errors here, when the default is
/// needed — as on the pin.
///
/// `env` is the connection state a connection-state function
/// reads (`random()`, `last_insert_rowid()`, ...); without one
/// such a default does not evaluate (`Unsupported`) — which is
/// how the catalog keeps it unfolded, for evaluation per row.
///
/// The value, and whether it has the JSON subtype.
pub fn eval_default<E>(
    text: &[u8],
    arena: &Arena,
    lim: Limits,
    clock: &mut Clock,
    env: Option<&crate::query::Env>,
) -> Result<(OwnedValue, IsJson), E> {
    let (r, row) = prepare_default::<E>(text, arena, lim, clock)?;
    eval_prepared_default::<E>(&r, &row, env)
}

/// The resolved expression of a DEFAULT and the clock row it reads
/// (`eval_default`'s first half, v0.16): the clock is read here
/// when the expression names it, once per statement.
pub fn prepare_default<E>(
    text: &[u8],
    arena: &Arena,
    lim: Limits,
    clock: &mut Clock,
) -> Result<(RExpr, RowData), E> {
    resolve_default::<E>(&parse_rule::<E>(text, arena, lim)?, arena, clock)
}

/// `prepare_default` of the parsed expression.
fn resolve_default<E>(e: &Expr, arena: &Arena, clock: &mut Clock) -> Result<(RExpr, RowData), E> {
    let mut cols = AVec::new();
    for c in CTIME.iter() {
        cols.push((copy(c), Affinity::Blob));
    }
    let mut srcs = AVec::new();
    srcs.push(SourceDesc::new(AVec::new(), cols, None, false));
    let mut offsets = AVec::new();
    offsets.push(0);
    let cur = ScopeGroup::new(srcs, offsets, 0);
    let mut planner = subquery_refused::<E>(SchemaKind::NotConstantDefault);
    let r = match resolve_scoped::<E>(e, arena, &cur, &[], &mut planner) {
        Err(Error::Schema {
            kind: SchemaKind::UnknownColumn | SchemaKind::AmbiguousColumn,
        }) => {
            return Err(Error::Schema {
                kind: SchemaKind::NotConstantDefault,
            });
        }
        other => other.map_err(|e| crate::error::stored(arena, e))?,
    };
    // The pin looks an aggregate up as a plain function here.
    if has_agg(&r) {
        #[cfg(feature = "error_text")]
        expr_any(e, &mut |x| {
            let name = crate::query::agg_call(x, arena);
            if let Some(n) = name {
                let n = crate::error::Nm(crate::sql::handle_bytes(arena, n));
                let key = crate::error::Key::Schema(SchemaKind::UnknownFunction);
                arena.say(key, None, format_args!("unknown function: {n}()"));
            }
            name.is_some()
        });
        return Err(Error::Schema {
            kind: SchemaKind::UnknownFunction,
        });
    }
    let mut row = RowData::empty();
    if expr_refs_range(&r, &RefRange::below(CTIME.len(), 0)) {
        let ms = clock.read::<E>()?;
        for v in clock_values(ms) {
            row.vals.push(v);
        }
    } else {
        for _ in CTIME.iter() {
            row.vals.push(OwnedValue::Null);
        }
    }
    Ok((r, row))
}

/// Evaluate a `prepare_default` result (v0.16): once per statement,
/// or once per row for a default that reads connection state
/// (`random()`, `last_insert_rowid()`, ... — the pin computes a
/// DEFAULT for each row it inserts).
///
/// The value, and whether it has the JSON subtype.
pub fn eval_prepared_default<E>(
    r: &RExpr,
    row: &RowData,
    env: Option<&crate::query::Env>,
) -> Result<(OwnedValue, IsJson), E> {
    let ctx = match env {
        Some(env) => Ctx::of(row).with(env),
        None => Ctx::of(row),
    };
    #[cfg(feature = "json")]
    return crate::query::eval_sub::<E>(r, &ctx);
    #[cfg(not(feature = "json"))]
    crate::query::eval::<E>(r, &ctx).map(|v| (v, ()))
}

/// One statement's view of the wall clock (v0.16): the
/// `Config::clock` hook is called at most once, on first need, and
/// every clock default the statement evaluates reads that same
/// instant (the pin's one `sqlite3StmtCurrentTime` per statement —
/// a row's CURRENT_DATE and CURRENT_TIME never straddle midnight).
pub struct Clock {
    now: Option<fn() -> i64>,
    ms: Option<i64>,
}

impl Clock {
    /// A clock that has not been read yet; `None` has no hook
    /// (reading it is `Error::NoClock`).
    pub fn new(now: Option<fn() -> i64>) -> Clock {
        Clock { now, ms: None }
    }

    /// The statement's instant, Unix milliseconds.
    pub fn read<E>(&mut self) -> Result<i64, E> {
        if let Some(ms) = self.ms {
            return Ok(ms);
        }
        let ms = self.now.ok_or(Error::NoClock)?();
        self.ms = Some(ms);
        Ok(ms)
    }
}

/// CURRENT_TIME, CURRENT_DATE and CURRENT_TIMESTAMP for a Unix
/// time in milliseconds (v0.16): UTC, `HH:MM:SS`, `YYYY-MM-DD`,
/// `YYYY-MM-DD HH:MM:SS`, seconds truncated — the pin's formats.
/// Outside years 0000..=9999 all three are NULL.
pub fn clock_values(ms: i64) -> [OwnedValue; 3] {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (H. Hinnant's
    // algorithm; every intermediate fits i64 for any i64 input
    // divided down to days).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    if !(0..=9999).contains(&y) {
        return [OwnedValue::Null, OwnedValue::Null, OwnedValue::Null];
    }
    let mut date = AVec::new();
    push_digits(&mut date, y, 4);
    date.push(b'-');
    push_digits(&mut date, m, 2);
    date.push(b'-');
    push_digits(&mut date, d, 2);
    let mut time = AVec::new();
    push_digits(&mut time, sod / 3600, 2);
    time.push(b':');
    push_digits(&mut time, sod / 60 % 60, 2);
    time.push(b':');
    push_digits(&mut time, sod % 60, 2);
    let mut stamp = date.clone();
    stamp.push(b' ');
    stamp.extend_from_slice(time.as_slice());
    [
        OwnedValue::Text(time),
        OwnedValue::Text(date),
        OwnedValue::Text(stamp),
    ]
}

/// `v` (0 <= v < 10^width) as exactly `width` decimal digits.
fn push_digits(out: &mut AVec<u8>, v: i64, width: u32) {
    let mut div = 10i64.pow(width.saturating_sub(1));
    while div > 0 {
        out.push(b'0' + (v / div % 10) as u8);
        div /= 10;
    }
}

/// Box helper for plan fields that are usually absent.
pub fn boxed_gen(r: &TableRules) -> Option<Box<GenCols>> {
    r.gcols.clone().map(Box::new)
}

// ---------------- CREATE TABLE ... AS SELECT (`sql`) ----------------

/// The pin's keywords (147, as `sqlite3_keyword_name` lists them;
/// verified against the oracle): a CREATE TABLE ... AS SELECT
/// column or table name that is one of them is double-quoted in
/// the derived schema text. The ones in small letters never fall back
/// to an identifier (`Parser::reserved`).
#[cfg(feature = "sql")]
pub(crate) const KEYWORDS: &str = "ABORT ACTION add AFTER all alter ALWAYS ANALYZE and as ASC ATTACH \
autoincrement BEFORE BEGIN between BY CASCADE case CAST check collate COLUMN commit CONFLICT \
constraint create CROSS CURRENT CURRENT_DATE CURRENT_TIME CURRENT_TIMESTAMP DATABASE default \
deferrable DEFERRED delete DESC DETACH distinct DO drop EACH else END escape except EXCLUDE \
EXCLUSIVE exists EXPLAIN FAIL FILTER FIRST FOLLOWING FOR foreign from FULL GENERATED GLOB group \
GROUPS having IF IGNORE IMMEDIATE in index INDEXED INITIALLY INNER insert INSTEAD intersect \
into is isnull join KEY LAST LEFT LIKE limit MATCH MATERIALIZED NATURAL NO not nothing notnull \
null NULLS OF OFFSET on or order OTHERS OUTER OVER PARTITION PLAN PRAGMA PRECEDING primary \
QUERY RAISE RANGE RECURSIVE references REGEXP REINDEX RELEASE RENAME REPLACE RESTRICT \
returning RIGHT ROLLBACK ROW ROWS SAVEPOINT select set table TEMP TEMPORARY then TIES to \
transaction TRIGGER UNBOUNDED union unique update using VACUUM values VIEW VIRTUAL when where \
WINDOW WITH WITHOUT";

/// The entry of `KEYWORDS` (in order, as `find_word` needs) for `w`.
#[cfg(feature = "sql")]
pub fn keyword(w: &[u8]) -> Option<&'static str> {
    crate::sql::parser::find_word(KEYWORDS, w)
}

#[cfg(feature = "sql")]
fn is_keyword(w: &[u8]) -> bool {
    keyword(w).is_some()
}

/// The pin's `identLength`: the name's length with each `"`
/// doubled, plus two quotes.
#[cfg(feature = "sql")]
fn ident_len(z: &[u8]) -> usize {
    z.len()
        .saturating_add(z.iter().filter(|b| **b == b'"').count())
        .saturating_add(2)
}

/// The pin's `identPut`: the name, double-quoted (inner `"`
/// doubled) when it is empty, starts with a digit, holds any byte
/// but an ASCII letter, digit or `_`, or is a keyword.
#[cfg(feature = "sql")]
fn ident_put(out: &mut AVec<u8>, z: &[u8]) {
    let j = z
        .iter()
        .position(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
        .unwrap_or(z.len());
    let quote = z.first().is_none_or(|b| b.is_ascii_digit()) || j < z.len() || is_keyword(z);
    if quote {
        out.push(b'"');
    }
    for b in z.iter() {
        out.push(*b);
        if *b == b'"' {
            out.push(b'"');
        }
    }
    if quote {
        out.push(b'"');
    }
}

/// The declared type CREATE TABLE ... AS SELECT gives a column of
/// affinity `aff` (the pin's `azType`): none for BLOB, else
/// ` TEXT`, ` NUM`, ` INT`, ` REAL`.
#[cfg(feature = "sql")]
fn aff_type(aff: Affinity) -> &'static [u8] {
    match aff {
        Affinity::Blob | Affinity::None => b"",
        Affinity::Text => b" TEXT",
        Affinity::Numeric => b" NUM",
        Affinity::Integer => b" INT",
        Affinity::Real => b" REAL",
    }
}

/// The `sqlite_schema.sql` text of a CREATE TABLE ... AS SELECT
/// table (the pin's `createTableStmt`, byte for byte): one line
/// when the names are short, else one column per line.
#[cfg(feature = "sql")]
pub fn ctas_sql(tname: &[u8], cols: &[(AVec<u8>, Affinity)]) -> AVec<u8> {
    let mut n = ident_len(tname);
    for (c, _) in cols.iter() {
        n = n.saturating_add(ident_len(c.as_slice())).saturating_add(5);
    }
    let (first, sep, end): (&[u8], &[u8], &[u8]) = if n < 50 {
        (b"", b",", b")")
    } else {
        (b"\n  ", b",\n  ", b"\n)")
    };
    let mut out = AVec::new();
    out.extend_from_slice(b"CREATE TABLE ");
    ident_put(&mut out, tname);
    out.push(b'(');
    for (i, (c, aff)) in cols.iter().enumerate() {
        out.extend_from_slice(if i == 0 { first } else { sep });
        ident_put(&mut out, c.as_slice());
        out.extend_from_slice(aff_type(*aff));
    }
    out.extend_from_slice(end);
    out
}

/// Make CREATE TABLE ... AS SELECT column names (since v0.16
/// also a derived table's and a view's) unique the pin's way
/// (`sqlite3ColumnsFromExprList`): a name equal (ignoring
/// case) to an earlier one loses any `:digits` suffix and takes
/// `:1`, `:2`, ... until unique. Past the fourth attempt the pin
/// switches to a random suffix (`sqlite3_randomness` once `cnt > 3`,
/// after `:4` is formed), which hipp cannot reproduce:
/// `Error::Unsupported` then (v0.17 fix: a fifth equal name, `:4`,
/// was refused).
pub fn unique_names<E>(names: &mut [AVec<u8>]) -> Result<(), E> {
    for i in 0..names.len() {
        // No column is named TRUE or FALSE (`sqlite3IsTrueOrFalse`).
        if let Some(n) = names.get_mut(i)
            && (eq_ci(n.as_slice(), b"true") || eq_ci(n.as_slice(), b"false"))
        {
            *n = copy(b"column");
            crate::record::render_int(i as i64 + 1, n);
        }
        let mut cnt = 0u32;
        loop {
            let (done, rest) = names.split_at_mut(i);
            let Some(cur) = rest.first_mut() else { break };
            if !done.iter().any(|d| eq_ci(d.as_slice(), cur.as_slice())) {
                break;
            }
            if cnt >= 4 {
                return Err(Error::Unsupported);
            }
            cnt += 1;
            let mut next = copy(name_stem(cur.as_slice()));
            next.push(b':');
            let mut digits = AVec::new();
            crate::record::render_int(i64::from(cnt), &mut digits);
            next.extend_from_slice(digits.as_slice());
            *cur = next;
        }
    }
    Ok(())
}

/// `name` without a `:N` suffix.
pub(crate) fn name_stem(name: &[u8]) -> &[u8] {
    let digits = name.iter().rev().take_while(|b| b.is_ascii_digit()).count();
    match name.get(..name.len() - digits) {
        Some([stem @ .., b':']) => stem,
        _ => name,
    }
}

/// The pin's `sqlite3ExprAffinity` of one resolved result item,
/// none read as BLOB (`query::item_result_affinity`: a scalar
/// subquery's is its rightmost core's, as the pin's `pSelect` is
/// that core — v0.17 review fix, ungated: hipp read the leftmost,
/// so `CREATE TABLE t2 AS SELECT (SELECT c FROM t UNION ALL SELECT
/// 1)` declared a REAL column the pin leaves untyped).
#[cfg(feature = "sql")]
pub fn item_affinity(e: &RExpr) -> Affinity {
    crate::query::item_result_affinity(e).unwrap_or(Affinity::Blob)
}

/// The pin's `sqlite3ExprDataType` bits of one later compound
/// core's result item (0x01 numeric-ish, 0x02 text, 0x04 blob),
/// which can demote the leftmost core's affinity.
#[cfg(feature = "sql")]
pub fn item_datatype(e: &RExpr) -> u8 {
    match e {
        // (`TK_COLLATE` and `TK_UPLUS` read their operand: v0.17 fix,
        // `SELECT real_c ... UNION ALL SELECT text_c COLLATE NOCASE`
        // is untyped on the pin, so its text rows stay text.)
        RExpr::Collate(x, ..) | RExpr::Pos(x) => item_datatype(x),
        RExpr::Literal(OwnedValue::Null) => 0x00,
        RExpr::Literal(OwnedValue::Text(_)) => 0x02,
        RExpr::Literal(OwnedValue::Blob(_)) => 0x04,
        RExpr::Binary(crate::sql::BinOp::Concat, ..) => 0x06,
        // (A window call and LIKE / GLOB are the pin's TK_FUNCTION
        // too: v0.17 review fix, a window arm no longer reads as a
        // REAL column's integers.)
        RExpr::Scalar(..) | RExpr::Agg { .. } | RExpr::Like(..) | RExpr::Win(..) => 0x07,
        RExpr::Column(..) | RExpr::Cast(..) | RExpr::Rowid(_) | RExpr::SubScalar(_) => {
            match item_affinity(e) {
                Affinity::Numeric | Affinity::Integer | Affinity::Real => 0x05,
                Affinity::Text => 0x06,
                Affinity::Blob | Affinity::None => 0x07,
            }
        }
        RExpr::Case {
            whens, otherwise, ..
        } => {
            let mut m = whens.iter().fold(0u8, |m, (_, t)| m | item_datatype(t));
            if let Some(o) = otherwise {
                m |= item_datatype(o);
            }
            m
        }
        _ => 0x01,
    }
}

/// Column `i`'s affinity as a compound SELECT's result column (the
/// pin's `sqlite3SubqueryColumnTypes`; v0.16, ungated on the v0.9
/// derived-table path): the leftmost core's `aff` — or, when that
/// item has none (`None`: a literal, an expression; not a column,
/// which has at least BLOB), the first later core's item that has
/// one (v0.17 review fix: `(SELECT 1 x UNION SELECT real_col ...)`
/// is REAL on the pin) — demoted to BLOB when any core's item can be
/// of the other class (a TEXT column with a numeric item elsewhere,
/// a numeric one with a text item), and a numeric CAST in the
/// leftmost core becoming NUMERIC (the pin's FLEXNUM). `head` is the
/// leftmost core, `tails` the later cores; `None` when no core's
/// item has an affinity.
///
/// A multi-row VALUES core (v0.17 review fix) is the pin's VALUES
/// co-routine: one item of no affinity that can be anything (`0x07`,
/// demoting any other affinity). A chain of one-row selects is cores
/// of its own already (the parser's `values_core`), at the left of
/// the compound, or later the subquery `SELECT * FROM (chain)` whose
/// columns have the chain's own affinity.
#[cfg(feature = "sql")]
#[inline(never)]
pub fn compound_affinity(
    aff: Option<Affinity>,
    head: &crate::query::SubPlan,
    tails: &[(
        crate::sql::CompoundOp,
        alloc::boxed::Box<crate::query::SubPlan>,
    )],
    i: usize,
) -> Option<Affinity> {
    // The units the pin's loop reads: `(affinity, sqlite3ExprDataType)`.
    let mut n = 0usize;
    let mut found: Option<Affinity> = None;
    let mut m = 0u8;
    let mut unit = |a: Option<Affinity>, d: u8| {
        n += 1;
        if found.is_none() {
            found = a;
        }
        // (Every core's bits: the found core's agree with the
        // affinity it gives, so they never demote it.)
        m |= d;
    };
    let item = |e: Option<&RExpr>| {
        e.map_or((None, 0), |e| {
            (crate::query::item_result_affinity(e), item_datatype(e))
        })
    };
    let head_item = match head.values.as_slice() {
        [] => {
            let e = head.items.as_slice().get(i);
            unit(aff, e.map_or(0, item_datatype));
            e
        }
        [r] => {
            let (a, d) = item(r.as_slice().get(i));
            unit(a, d);
            r.as_slice().get(i)
        }
        _ => {
            unit(None, 0x07);
            None
        }
    };
    for (_, tail) in tails {
        let (a, d) = match tail.values.as_slice() {
            [] => item(tail.items.as_slice().get(i)),
            [r] => item(r.as_slice().get(i)),
            _ => (None, 0x07),
        };
        unit(a, d);
    }
    let aff = found?;
    if n < 2 {
        return Some(aff);
    }
    Some(demote(aff, m, head_item))
}

/// Whether column `i` of `plan` has the pin's FLEXNUM affinity
/// (v0.17 review fix, CREATE TABLE ... AS): NUMERIC from a numeric
/// CAST in a compound's leftmost core (`demote`), or a FROM
/// subquery's such column read through the core that gives the
/// affinity. It leaves a REAL alone where NUMERIC makes `2.0` an
/// integer.
#[cfg(feature = "sql")]
pub fn flex_col(plan: &crate::query::SubPlan, i: usize) -> bool {
    use crate::query::item_result_affinity;
    fn item(p: &crate::query::SubPlan, i: usize) -> Option<&RExpr> {
        match p.values.as_slice() {
            [] => p.items.as_slice().get(i),
            [r] => r.as_slice().get(i),
            _ => None,
        }
    }
    let head = item(plan, i);
    if compound_affinity(
        head.and_then(item_result_affinity),
        plan,
        plan.compound.as_slice(),
        i,
    ) != Some(Affinity::Numeric)
    {
        return false;
    }
    if !plan.compound.is_empty() && matches!(head, Some(RExpr::Cast(..))) {
        return true;
    }
    // The core whose item gives the affinity.
    let mut cores = core::iter::once(plan).chain(plan.compound.iter().map(|(_, t)| &**t));
    let Some((c, mut e)) = cores.find_map(|c| {
        item(c, i)
            .filter(|e| item_result_affinity(e).is_some())
            .map(|e| (c, e))
    }) else {
        return false;
    };
    while let RExpr::Collate(x, ..) = e {
        e = x;
    }
    let RExpr::Column(slot, ..) = e else {
        return false;
    };
    let mut o = 0usize;
    for s in c.sources.iter() {
        if let Some(j) = slot.checked_sub(o).filter(|j| *j < s.ncols) {
            return s.derived.as_deref().is_some_and(|d| flex_col(d, j));
        }
        o = o.saturating_add(s.ncols);
    }
    false
}

/// `compound_affinity`'s demotion of a compound column's affinity
/// `aff` by its cores' datatype bits `m` (`head`: the leftmost item).
#[cfg(feature = "sql")]
fn demote(aff: Affinity, m: u8, head: Option<&RExpr>) -> Affinity {
    let numeric = matches!(aff, Affinity::Numeric | Affinity::Integer | Affinity::Real);
    if aff == Affinity::Blob {
        aff
    } else if (aff == Affinity::Text && m & 0x01 != 0) || (numeric && m & 0x02 != 0) {
        Affinity::Blob
    } else if numeric && matches!(head, Some(RExpr::Cast(..))) {
        Affinity::Numeric
    } else {
        aff
    }
}

/// A FROM subquery's row as its reader sees it (v0.17 review fix,
/// ungated `sql`): the integers of its `SubPlan::real_cols` read as
/// reals (the pin's `OP_RealAffinity`).
#[cfg(feature = "sql")]
pub fn real_row(row: &mut [OwnedValue], cols: &[usize]) {
    for c in cols {
        if let Some(v) = row.get_mut(*c)
            && let OwnedValue::Integer(x) = *v
        {
            *v = OwnedValue::Real(x as f64);
        }
    }
}

/// The clock keywords with and without the `datetime` leaf (v0.16;
/// run by `cargo test --lib` for `full`, which lacks the leaf, and
/// for `max`, which has it).
#[cfg(all(test, feature = "sql"))]
mod clock_tests {
    use crate::session::{Config, Connection, Step};
    use crate::storage::{MemStorage, block_on};
    use alloc::string::String;
    use alloc::vec::Vec;

    fn fixed() -> i64 {
        1_700_000_000_123
    }

    async fn rows(db: &mut Connection<MemStorage>, sql: &str) -> Option<Vec<String>> {
        let mut q = db.prepare(sql).await.ok()?;
        let mut out = Vec::new();
        while q.step().await.ok()? == Step::Row {
            let mut line = String::new();
            for i in 0..q.column_count() {
                if i > 0 {
                    line.push('|');
                }
                match q.column_value(i) {
                    Some(crate::Value::Text(b)) => {
                        line.push_str(core::str::from_utf8(b).unwrap_or("?"))
                    }
                    Some(crate::Value::Integer(v)) => {
                        let mut t = crate::arena::AVec::new();
                        crate::record::render_int(v, &mut t);
                        line.push_str(core::str::from_utf8(t.as_slice()).unwrap_or("?"));
                    }
                    _ => line.push('?'),
                }
            }
            out.push(line);
        }
        Some(out)
    }

    #[test]
    fn clock_keywords() {
        block_on(async {
            let cfg = Config::default().clock(fixed);
            let mut db = Connection::open(MemStorage::new(), cfg)
                .await
                .unwrap_or_else(|_| panic!("open"));
            let setup = [
                "CREATE TABLE t(\"current_date\", a DEFAULT CURRENT_TIMESTAMP, \
                 b DEFAULT (CURRENT_DATE || 'x'), c DEFAULT current_time)",
                "INSERT INTO t(\"current_date\") VALUES (5)",
            ];
            for s in setup {
                assert!(rows(&mut db, s).await.is_some(), "{s}");
            }
            let got = rows(&mut db, "SELECT a, b, c FROM t").await;
            assert_eq!(
                got.as_deref(),
                Some(&[String::from("2023-11-14 22:13:20|2023-11-14x|22:13:20")][..])
            );
            // The bare keyword never reads the table's column.
            let kw = rows(&mut db, "SELECT current_date FROM t").await;
            #[cfg(feature = "datetime")]
            assert_eq!(kw.as_deref(), Some(&[String::from("2023-11-14")][..]));
            #[cfg(not(feature = "datetime"))]
            assert_eq!(kw, None);
            let q = rows(&mut db, "SELECT \"current_date\" FROM t").await;
            assert_eq!(q.as_deref(), Some(&[String::from("5")][..]));
            // `current_date()` is a syntax error, as on the pin.
            assert_eq!(rows(&mut db, "SELECT current_date()").await, None);
        });
    }
}
