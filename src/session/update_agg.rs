//! `UPDATE ... FROM` whose SET values aggregate or call a
//! window function (v0.17, `nested_from`):
//! `UPDATE u SET n = max(t.a) FROM t WHERE ...`.
//!
//! The pin collects an UPDATE ... FROM's rows with a SELECT of the
//! target's key and the SET values over the target joined with the FROM
//! clause (`updateFromSelect`). An aggregate among the values makes that
//! SELECT an aggregate one: a single row, whose key is a bare column. So
//! the statement updates one row at most: the row of the maximum for one
//! `max()`, the last row read for a `count()`, none when nothing joins.
//!
//! A window call among the values is allowed there likewise, one row per
//! joined row.
//!
//! hipp plans the same SELECT as the one FROM subquery of an UPDATE that
//! finds its row by that key.

use super::*;
use crate::arena::ABytes;
use crate::schema::TableDef;
use crate::sql::parser::star_select;
use crate::sql::{BinOp, FromSource, IndexHint};

/// The parts of the UPDATE being planned.
pub(super) struct Parts<'a> {
    pub table: &'a ABytes,
    pub alias: &'a Option<ABytes>,
    pub conflict: ConflictAction,
    pub assignments: &'a AVec<(ABytes, Expr)>,
    pub from: &'a AVec<FromSource>,
    pub filter: &'a Option<Expr>,
    pub returning: &'a AVec<SelectItem>,
    pub indexed: Option<IndexHint>,
}

impl<S: Storage> Connection<S> {
    /// Plan `u`, an UPDATE of `t` whose SET values no single joined row gives.
    #[inline(never)]
    pub(super) fn plan_update_agg(
        &self,
        arena: &Arena,
        t: &TableDef,
        u: &Parts<'_>,
    ) -> Result<Plan, S::Error> {
        let ca = &self.catalog_arena;
        let column = |table: Option<ABytes>, name: ABytes| Expr::Column {
            table,
            name,
            schema: None,
            dquoted: false,
        };
        // The target's key: its rowid, or its PRIMARY KEY's columns.
        let mut key: AVec<ABytes> = AVec::new();
        if t.has_rowid() {
            let named = |n: &[u8]| t.columns.iter().any(|c| eq_ci(handle_bytes(ca, c.name), n));
            let name = match t.rowid_alias.and_then(|i| t.columns.as_slice().get(i)) {
                Some(c) => handle_bytes(ca, c.name),
                None => crate::nested::rowid_alias(named).ok_or(Error::Unsupported)?,
            };
            key.push(arena.alloc_copy_handle(name)?);
        } else {
            let pk = t.auto_sets.iter().find(|s| s.primary_key);
            for k in pk.iter().flat_map(|s| s.columns.iter()) {
                let c = k.col.and_then(|i| t.columns.as_slice().get(i));
                let c = c.ok_or(Error::Unsupported)?;
                key.push(arena.alloc_copy_handle(handle_bytes(ca, c.name))?);
            }
        }
        let target = u.alias.unwrap_or(*u.table);
        let mut values: AVec<Expr> = AVec::new();
        for k in key.iter() {
            values.push(column(Some(target), *k));
        }
        for (_, e) in u.assignments.iter() {
            values.push(e.clone());
        }
        // The SELECT, each item under a name no statement can write.
        let mut rows = star_select(*u.table, *u.alias, u.filter.clone(), AVec::new(), arena);
        rows.items.clear();
        let mut names: AVec<Expr> = AVec::new();
        for (i, e) in values.iter().enumerate() {
            let mut n: AVec<u8> = AVec::new();
            n.push(0);
            crate::record::render_int(i64::try_from(i).unwrap_or(i64::MAX), &mut n);
            let n = arena.alloc_copy_handle(n.as_slice())?;
            rows.items
                .push(SelectItem::Expr(e.clone(), Some(n), ABytes::EMPTY));
            names.push(column(None, n));
        }
        if let Some(f) = rows.from.as_mut_slice().first_mut() {
            f.indexed = u.indexed;
        }
        let wrap = |s: crate::sql::SelectStmt| -> AVec<FromSource> {
            let mut from = star_select(ABytes::EMPTY, None, None, AVec::new(), arena).from;
            if let Some(f) = from.as_mut_slice().first_mut() {
                f.derived = Some(Box::new(s));
            }
            from
        };
        // The FROM clause is a parenthesised join, whose USING and RIGHT
        // JOIN do not reach the target. (Without those its sources can
        // stand beside it.)
        let mut from = u.from.clone();
        let apart = |f: &FromSource| f.natural || !f.using.is_empty() || f.kind.pads_left();
        if from.iter().any(apart) {
            let mut inner = star_select(ABytes::EMPTY, None, None, AVec::new(), arena);
            inner.items.clear();
            inner.items.push(SelectItem::Nested);
            inner.from = from;
            from = wrap(inner);
        }
        for f in from.iter() {
            rows.from.push(f.clone());
        }
        let mut filter = None;
        let mut sets: AVec<(ABytes, Expr)> = AVec::new();
        let (keys, vals) = names.as_slice().split_at(key.len());
        for (k, n) in key.iter().zip(keys) {
            let eq = Expr::Binary(
                BinOp::Eq,
                Box::new(column(Some(target), *k)),
                Box::new(n.clone()),
            );
            filter = Some(match filter {
                None => eq,
                Some(f) => Expr::Binary(BinOp::And, Box::new(f), Box::new(eq)),
            });
        }
        for ((c, _), v) in u.assignments.iter().zip(vals) {
            sets.push((*c, v.clone()));
        }
        let mut plan = self.plan_update(
            arena,
            u.table,
            u.alias,
            u.conflict,
            &sets,
            &wrap(rows),
            &filter,
            u.returning,
            None,
        )?;
        if let Plan::Update { agg_from, .. } = &mut plan {
            *agg_from = true;
        }
        Ok(plan)
    }
}
