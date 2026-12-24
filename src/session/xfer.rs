//! `INSERT INTO d SELECT * FROM s` between tables of one shape: the pin's
//! `xferOptimization`. The records are copied as they are, and so are the
//! entries of each index, in key order.
//!
//! It is more than a shortcut. A table with indexes and no INTEGER
//! PRIMARY KEY keeps the source's rowids when it was empty, and the
//! indexes come out packed as a bulk load packs them.

use super::*;
use crate::arena::ABytes;
use crate::schema::{Column, IndexDef, IndexOrigin, TableDef};
use crate::sql::ast::SelectItem;

/// What to copy.
struct Transfer {
    from: u32,
    to: u32,
    /// The table has an INTEGER PRIMARY KEY.
    ipk: bool,
    /// The target must hold no row.
    empty: bool,
    /// Each index of the target, in the pin's list order: its source, its
    /// own root and its order.
    indexes: AVec<(u32, u32, AVec<crate::record::KeyOrder>)>,
}

/// Two optional texts of one catalog are the same.
fn same_text(ca: &Arena, a: Option<ABytes>, b: Option<ABytes>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => handle_bytes(ca, a) == handle_bytes(ca, b),
        (None, None) => true,
        _ => false,
    }
}

/// The conflict clause the pin gives a unique index (`Index.onError`).
fn index_action(ix: &IndexDef) -> Option<ConflictAction> {
    match ix.origin {
        IndexOrigin::Explicit if ix.unique => Some(ConflictAction::Abort),
        _ => ix.conflict,
    }
}

/// Index `d` holds for its table just what `s` holds for its own
/// (`xferCompatibleIndex`).
fn same_index(ca: &Arena, d: &IndexDef, s: &IndexDef) -> bool {
    #[cfg(feature = "expr_index")]
    let same_ext = match (&d.ext, &s.ext) {
        (Some(d), Some(s)) => {
            same_text(ca, d.filter, s.filter)
                && d.exprs.len() == s.exprs.len()
                && d.exprs
                    .iter()
                    .zip(s.exprs.iter())
                    .all(|(d, s)| same_text(ca, *d, *s))
        }
        (None, None) => true,
        _ => false,
    };
    #[cfg(not(feature = "expr_index"))]
    let same_ext = {
        let _ = ca;
        true
    };
    same_ext
        && !d.opaque
        && !s.opaque
        && d.unique == s.unique
        && index_action(d) == index_action(s)
        && d.columns.len() == s.columns.len()
        && d.columns
            .iter()
            .zip(s.columns.iter())
            .all(|(d, s)| d.col == s.col && d.desc == s.desc && d.coll == s.coll)
}

/// Column `i` of the target takes what the source's holds.
fn same_column(ca: &Arena, i: usize, d: &Column, s: &Column) -> bool {
    let default = |c: &Column| literal_owned(ca, c.default);
    d.affinity == s.affinity
        && d.coll == s.coll
        && (s.not_null || !d.not_null)
        && d.stored == s.stored
        && same_text(ca, d.gen_expr, s.gen_expr)
        && (i == 0 || (default(d) == default(s) && same_text(ca, d.default_expr, s.default_expr)))
}

/// Every value a column of the source holds is one the target takes: a
/// STRICT table's types are its own or `ANY`.
fn same_strict(ca: &Arena, d: &TableDef, s: &TableDef) -> bool {
    let int = |t: &[u8]| eq_ci(t, b"INT") || eq_ci(t, b"INTEGER");
    !d.strict
        || (s.strict
            && d.columns.iter().zip(s.columns.iter()).all(|(d, s)| {
                let (d, s) = (handle_bytes(ca, d.decl), handle_bytes(ca, s.decl));
                eq_ci(d, b"ANY") || eq_ci(d, s) || (int(d) && int(s))
            }))
}

/// The texts of `t` that name its columns (CHECKs, generated columns,
/// index expressions) mean the same in `s`: the columns have the same
/// names. (The pin compares the parsed trees; a rowid in a CHECK rules
/// the transfer out there, so any mention of one does here.)
fn same_names(ca: &Arena, d: &TableDef, s: &TableDef) -> bool {
    let rowid = |c: &ABytes| {
        let t = handle_bytes(ca, *c);
        [&b"rowid"[..], b"oid"]
            .iter()
            .any(|n| t.windows(n.len()).any(|w| eq_ci(w, n)))
    };
    d.columns
        .iter()
        .zip(s.columns.iter())
        .all(|(d, s)| eq_ci(handle_bytes(ca, d.name), handle_bytes(ca, s.name)))
        && (d.rowid_alias.is_some() || !d.checks.iter().any(rowid))
}

impl<S: Storage> Statement<'_, S> {
    /// The transfer this INSERT can be, if any.
    fn transfer_plan(&self) -> Option<Transfer> {
        let (
            Ast::Insert {
                table,
                columns: None,
                select: Some(sel),
                conflict,
                ..
            },
            Plan::Insert {
                root,
                select: Some(plan),
                upsert: None,
                returning,
                ..
            },
        ) = (&self.ast, &self.plan)
        else {
            return None;
        };
        // ---- `SELECT * FROM s` and no more ----
        let ([SelectItem::Star(_)], [src], [from]) = (
            sel.items.as_slice(),
            sel.from.as_slice(),
            plan.sources.as_slice(),
        ) else {
            return None;
        };
        if !returning.is_empty()
            || sel.distinct
            || sel.filter.is_some()
            || !sel.group_by.is_empty()
            || sel.having.is_some()
            || !sel.order_by.is_empty()
            || sel.limit.is_some()
            || !sel.compound.is_empty()
            || sel.with.is_some()
            || src.derived.is_some()
            || src.args.is_some()
            || from.derived.is_some()
            || from.rec != 0
            || from.temp
        {
            return None;
        }
        // ---- between two tables of one shape ----
        let (cat, ca) = (&self.conn.catalog, &self.conn.catalog_arena);
        let d = cat.find(ca, handle_bytes(&self.arena, *table))?;
        let s = cat.find(ca, handle_bytes(&self.arena, src.table))?;
        if d.root != *root
            || s.root != from.root
            || s.root == d.root
            || s.usable::<()>().is_err()
            || d.has_rowid() != s.has_rowid()
            || d.columns.len() != s.columns.len()
            || d.rowid_alias != s.rowid_alias
            || !same_strict(ca, d, s)
            || !d
                .columns
                .iter()
                .zip(s.columns.iter())
                .enumerate()
                .all(|(i, (d, s))| same_column(ca, i, d, s))
            || d.checks.len() != s.checks.len()
            || !d
                .checks
                .iter()
                .zip(s.checks.iter())
                .all(|(d, s)| same_text(ca, Some(*d), Some(*s)))
        {
            return None;
        }
        let mut texts = !d.checks.is_empty() || d.has_generated();
        // ---- whose indexes match ----
        let ours = self.conn.table_indexes(handle_bytes(ca, d.name));
        let theirs = self.conn.table_indexes(handle_bytes(ca, s.name));
        let mut indexes = AVec::new();
        let mut unique = false;
        for ix in ours.iter() {
            unique |= ix.unique;
            texts |= !ix.plain();
            let from = theirs.iter().find(|s| same_index(ca, ix, s))?;
            let mut order = AVec::new();
            for c in ix.columns.iter() {
                order.push(crate::record::KeyOrder {
                    desc: c.desc,
                    coll: c.coll,
                });
            }
            #[cfg(feature = "without_rowid")]
            if let Some(o) = self.conn.pager.wr.orders_of(ix.root) {
                order = o;
            }
            indexes.push((from.root, ix.root, order));
        }
        if texts && !same_names(ca, d, s) {
            return None;
        }
        let ipk = d.rowid_alias.is_some();
        let act = conflict.over(if ipk { d.ipk_conflict } else { None });
        Some(Transfer {
            from: s.root,
            to: d.root,
            ipk,
            empty: unique
                || (!ipk && !indexes.is_empty())
                || !matches!(act, ConflictAction::Abort | ConflictAction::Rollback),
            indexes,
        })
    }

    /// Run the INSERT as a transfer. `false`: it is not one, and nothing
    /// was written.
    pub(super) async fn transfer(&mut self) -> Result<bool, S::Error> {
        #[cfg(feature = "triggers")]
        if self.trig.is_some() {
            return Ok(false);
        }
        #[cfg(feature = "foreign_keys")]
        if self.fk_active() {
            return Ok(false);
        }
        let Some(x) = self.transfer_plan() else {
            return Ok(false);
        };
        let mut buf = AVec::new();
        if x.empty
            && ScanCursor::new(x.to)
                .next_row_into(&mut self.conn.pager, &mut buf)
                .await?
                .is_some()
        {
            return Ok(false);
        }
        #[cfg(feature = "without_rowid")]
        let rows = !self.conn.pager.wr.is_raw(x.to);
        #[cfg(not(feature = "without_rowid"))]
        let rows = true;
        if rows {
            let mut cur = ScanCursor::new(x.from);
            while let Some(id) = cur.next_row_into(&mut self.conn.pager, &mut buf).await? {
                let pager = &mut self.conn.pager;
                let rowid = if x.ipk || !x.indexes.is_empty() {
                    id
                } else {
                    btree::new_rowid(pager, x.to).await?
                };
                if let Some(ai) = self.autoinc.as_mut() {
                    ai.counter = ai.counter.max(rowid);
                }
                let slot = btree::row_slot(pager, x.to, rowid, buf.as_slice(), true).await?;
                if slot.is_hit() {
                    return Err(self.conn.rowid_failed(&self.arena, x.to));
                }
                btree::store_row(pager, x.to, rowid, buf.as_slice(), slot).await?;
                self.conn.env.note_insert(rowid);
            }
        }
        for (from, to, order) in x.indexes.iter() {
            let pager = &mut self.conn.pager;
            let keys = btree::index_payloads(pager, *from).await?;
            for k in keys.iter() {
                btree::index_put(pager, *to, k.as_slice(), order.as_slice(), None, true).await?;
                if *to == x.to {
                    self.conn.env.note_change();
                }
            }
        }
        Ok(true)
    }
}
