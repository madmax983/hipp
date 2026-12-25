//! `INSERT INTO d SELECT * FROM s` between tables of one shape: the pin's
//! `xferOptimization`. The records are copied as they are, and so are the
//! entries of each index, in key order.
//!
//! It is more than a shortcut. A table with indexes and no INTEGER
//! PRIMARY KEY keeps the source's rowids when it was empty, and the
//! indexes come out packed as a bulk load packs them.
//!
//! The source may be a table of another database. A statement that can
//! read that database's file in place (`At`) copies as within one
//! database. Any other gets the rows as values, with the rowids to give
//! them (`Statement::kept`): the same answers, but not the packed
//! indexes.

use super::*;
use crate::arena::ABytes;
use crate::schema::{Column, IndexDef, IndexOrigin, TableDef};
use crate::sql::FromSource;
use crate::sql::ast::SelectItem;

/// The database a copy reads.
#[derive(Clone, Copy)]
enum At {
    /// The one it writes.
    Here,
    /// The TEMP database, from a statement of main.
    Temp,
    /// An attached database (its index), from a statement of main.
    #[cfg(feature = "attach")]
    Att(usize),
    /// One lent to the attached or TEMP database written (`far`).
    #[cfg(feature = "attach_index")]
    Lent(u8),
}

/// Run `$call`, which reads through pager `$p`, on database `$at`.
macro_rules! on_src {
    ($st:expr, $at:expr, |$p:ident| $call:expr) => {
        match $at {
            At::Here => {
                let $p = &mut $st.conn.pager;
                $call.await?
            }
            At::Temp => {
                let c = $st.conn.temp.as_deref_mut().ok_or(Error::Unsupported)?;
                let $p = &mut c.pager;
                $call.await.map_err(super::temp::mem_err)?
            }
            #[cfg(feature = "attach")]
            At::Att(i) => {
                let a = $st.conn.attached.as_mut_slice().get_mut(i);
                let $p = &mut a.ok_or(Error::Unsupported)?.conn.pager;
                $call.await?
            }
            #[cfg(feature = "attach_index")]
            At::Lent(d) => {
                let c = $st.conn.lent_mut(d).ok_or(Error::Unsupported)?;
                let $p = &mut c.pager;
                $call.await.map_err(super::temp::mem_err)?
            }
        }
    };
}

/// A table with its indexes, in its own database's catalog.
struct Side<'a> {
    ca: &'a Arena,
    t: &'a TableDef,
    /// In the pin's list order.
    indexes: AVec<&'a IndexDef>,
}

impl<'a> Side<'a> {
    fn of<T: Storage>(c: &'a Connection<T>, name: &[u8]) -> Option<Side<'a>> {
        let ca = &c.catalog_arena;
        let t = c.catalog.find(ca, name)?;
        Some(Side {
            ca,
            t,
            indexes: c.catalog.index_list(ca, handle_bytes(ca, t.name)),
        })
    }
}

/// What to copy.
pub(super) struct Transfer {
    at: At,
    from: u32,
    to: u32,
    /// The table has an INTEGER PRIMARY KEY.
    ipk: bool,
    /// The target must hold no row.
    pub(super) empty: bool,
    /// Each index of the target, in the pin's list order: its source, its
    /// own root and its order.
    indexes: AVec<(u32, u32, AVec<crate::record::KeyOrder>)>,
}

/// The arenas of the target's catalog and of the source's.
type Two<'a> = (&'a Arena, &'a Arena);

/// Two optional texts, the target's and the source's, are the same.
fn same_text(ca: Two<'_>, d: Option<ABytes>, s: Option<ABytes>) -> bool {
    match (d, s) {
        (Some(d), Some(s)) => handle_bytes(ca.0, d) == handle_bytes(ca.1, s),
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
fn same_index(ca: Two<'_>, d: &IndexDef, s: &IndexDef) -> bool {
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
fn same_column(ca: Two<'_>, i: usize, d: &Column, s: &Column) -> bool {
    d.affinity == s.affinity
        && d.coll == s.coll
        && (s.not_null || !d.not_null)
        && d.stored == s.stored
        && same_text(ca, d.gen_expr, s.gen_expr)
        && (i == 0
            || (literal_owned(ca.0, d.default) == literal_owned(ca.1, s.default)
                && same_text(ca, d.default_expr, s.default_expr)))
}

/// Every value a column of the source holds is one the target takes: a
/// STRICT table's types are its own or `ANY`.
fn same_strict(ca: Two<'_>, d: &TableDef, s: &TableDef) -> bool {
    let int = |t: &[u8]| eq_ci(t, b"INT") || eq_ci(t, b"INTEGER");
    !d.strict
        || (s.strict
            && d.columns.iter().zip(s.columns.iter()).all(|(d, s)| {
                let (d, s) = (handle_bytes(ca.0, d.decl), handle_bytes(ca.1, s.decl));
                eq_ci(d, b"ANY") || eq_ci(d, s) || (int(d) && int(s))
            }))
}

/// The texts of `t` that name its columns (CHECKs, generated columns,
/// index expressions) mean the same in `s`: the columns have the same
/// names. (The pin compares the parsed trees; a rowid in a CHECK rules
/// the transfer out there, so any mention of one does here.)
fn same_names(ca: Two<'_>, d: &TableDef, s: &TableDef) -> bool {
    let rowid = |c: &ABytes| {
        let t = handle_bytes(ca.0, *c);
        [&b"rowid"[..], b"oid"]
            .iter()
            .any(|n| t.windows(n.len()).any(|w| eq_ci(w, n)))
    };
    d.columns
        .iter()
        .zip(s.columns.iter())
        .all(|(d, s)| eq_ci(handle_bytes(ca.0, d.name), handle_bytes(ca.1, s.name)))
        && (d.rowid_alias.is_some() || !d.checks.iter().any(rowid))
}

/// `INSERT INTO d SELECT * FROM s` and no more: `d`, `s` and the conflict
/// clause.
fn whole_copy(ast: &Ast) -> Option<(ABytes, &FromSource, ConflictAction)> {
    let Ast::Insert {
        table,
        columns: None,
        select: Some(sel),
        conflict,
        upsert,
        returning,
        ..
    } = ast
    else {
        return None;
    };
    let ([SelectItem::Star(_)], [src]) = (sel.items.as_slice(), sel.from.as_slice()) else {
        return None;
    };
    let plain = upsert.is_none()
        && returning.is_empty()
        && !sel.distinct
        && sel.filter.is_none()
        && sel.group_by.is_empty()
        && sel.having.is_none()
        && sel.order_by.is_empty()
        && sel.limit.is_none()
        && sel.compound.is_empty()
        && sel.with.is_none()
        && src.derived.is_none()
        && src.args.is_none();
    plain.then_some((*table, src, *conflict))
}

/// `whole_copy` of a statement that runs on another database, in names that
/// outlive its text.
#[derive(Clone)]
pub(super) struct Whole {
    table: AVec<u8>,
    src: AVec<u8>,
    conflict: ConflictAction,
}

impl Whole {
    pub(super) fn of(ast: &Ast, arena: &Arena) -> Option<Whole> {
        let (table, src, conflict) = whole_copy(ast)?;
        Some(Whole {
            table: copy_vec(handle_bytes(arena, table)),
            src: copy_vec(handle_bytes(arena, src.table)),
            conflict,
        })
    }
}

/// The copy of `s` to `d`, two tables of one shape whose indexes match.
/// `None`: they are not, or are one table.
fn shape(d: &Side<'_>, s: &Side<'_>, at: At, conflict: ConflictAction) -> Option<Transfer> {
    let ca = (d.ca, s.ca);
    let (ours, theirs) = (&d.indexes, &s.indexes);
    let (d, s) = (d.t, s.t);
    if (matches!(at, At::Here) && s.root == d.root)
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
        indexes.push((from.root, ix.root, order));
    }
    if texts && !same_names(ca, d, s) {
        return None;
    }
    let ipk = d.rowid_alias.is_some();
    let act = conflict.over(if ipk { d.ipk_conflict } else { None });
    Some(Transfer {
        at,
        from: s.root,
        to: d.root,
        ipk,
        empty: unique
            || (!ipk && !indexes.is_empty())
            || !matches!(act, ConflictAction::Abort | ConflictAction::Rollback),
        indexes,
    })
}

/// What a copy of a whole table does that inserting its rows one by one
/// would not, for a statement that is handed the rows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Rowwise {
    /// An empty target takes the rowids, and checks no foreign key.
    Keep,
    /// Any target checks no foreign key.
    #[cfg_attr(not(feature = "foreign_keys"), allow(dead_code))]
    Free,
}

fn rowwise(d: &Side<'_>, s: &Side<'_>, conflict: ConflictAction) -> Option<Rowwise> {
    let x = shape(d, s, At::Temp, conflict)?;
    if !x.empty {
        return Some(Rowwise::Free);
    }
    (d.t.has_rowid() && !x.ipk && !x.indexes.is_empty()).then_some(Rowwise::Keep)
}

impl<S: Storage> Connection<S> {
    /// Whether an INSERT into `t` may be a copy. A table with foreign keys
    /// of its own is checked row by row, and `PRAGMA count_changes` counts
    /// rows as they go in.
    fn may_copy(&self, t: &TableDef) -> bool {
        #[cfg(feature = "pragma_settings")]
        if self.setting(super::settings::Flag::CountChanges) {
            return false;
        }
        #[cfg(feature = "foreign_keys")]
        if self.prag.foreign_keys && self.has_fkeys(t) {
            return false;
        }
        let _ = t;
        true
    }

    /// The copy the INSERT `ast` can be, if any (triggers apart).
    pub(super) fn copy_plan(&self, ast: &Ast, plan: &Plan, arena: &Arena) -> Option<Transfer> {
        let (table, src, conflict) = whole_copy(ast)?;
        let Plan::Insert {
            root,
            select: Some(p),
            ..
        } = plan
        else {
            return None;
        };
        let [from] = p.sources.as_slice() else {
            return None;
        };
        if from.derived.is_some() || from.rec != 0 {
            return None;
        }
        let d = Side::of(self, handle_bytes(arena, table))?;
        if d.t.root != *root || !self.may_copy(d.t) {
            return None;
        }
        let name = handle_bytes(arena, src.table);
        let own = !self.is_temp;
        #[cfg(feature = "attach")]
        let own = own && self.alias.is_none();
        #[cfg(feature = "attach")]
        let ext = self.ext.borrow();
        #[cfg(feature = "attach")]
        let ext = usize::from(from.ext)
            .checked_sub(1)
            .and_then(|k| ext.as_slice().get(k));
        #[cfg(not(feature = "attach"))]
        let ext: Option<()> = None;
        let (s, at) = match ext {
            _ if !from.temp => (Side::of(self, name)?, At::Here),
            None if own => (Side::of(self.temp.as_deref()?, name)?, At::Temp),
            #[cfg(feature = "attach")]
            Some(e) if own => {
                let i = usize::from(e.db).checked_sub(2)?;
                let c = &self.attached.as_slice().get(i)?.conn;
                (Side::of(c, e.name.as_slice())?, At::Att(i))
            }
            #[cfg(feature = "attach_index")]
            Some(e) => (
                Side::of(self.lent(e.db)?, e.name.as_slice())?,
                At::Lent(e.db),
            ),
            _ => return None,
        };
        if from.root > 1 && s.t.root != from.root {
            return None;
        }
        #[cfg_attr(not(feature = "without_rowid"), allow(unused_mut))]
        let mut x = shape(&d, &s, at, conflict)?;
        #[cfg(feature = "without_rowid")]
        for (_, to, order) in x.indexes.as_mut_slice().iter_mut() {
            if let Some(o) = self.pager.wr.orders_of(*to) {
                *order = o;
            }
        }
        Some(x)
    }

    /// The table (its database in main's numbering, its name) whose rows
    /// the write `w` of the TEMP database, fed by `feed`, puts in, and
    /// how.
    pub(super) fn kept_feed(
        &self,
        w: &Whole,
        feed: &crate::query::SubPlan,
    ) -> Option<(u8, AVec<u8>, Rowwise)> {
        let [from] = feed.sources.as_slice() else {
            return None;
        };
        if from.derived.is_some() || from.rec != 0 {
            return None;
        }
        let d = Side::of(self.temp.as_deref()?, w.table.as_slice())?;
        if !from.temp {
            let s = Side::of(self, w.src.as_slice())?;
            if from.root != s.t.root {
                return None;
            }
            return Some((0, w.src.clone(), rowwise(&d, &s, w.conflict)?));
        }
        #[cfg(feature = "attach")]
        {
            let ext = self.ext.borrow();
            let e = ext.as_slice().get(usize::from(from.ext).wrapping_sub(1))?;
            let i = usize::from(e.db).checked_sub(2)?;
            let c = &self.attached.as_slice().get(i)?.conn;
            let s = Side::of(c, e.name.as_slice())?;
            Some((e.db, e.name.clone(), rowwise(&d, &s, w.conflict)?))
        }
        #[cfg(not(feature = "attach"))]
        None
    }

    /// How the write `w`, routed to database `db` (`Plan::Att`), puts in
    /// the rows of its one table of another database, `name` of database
    /// `from`.
    #[cfg(feature = "attach")]
    pub(super) fn kept_att(&self, w: &Whole, db: usize, from: u8, name: &[u8]) -> Option<Rowwise> {
        let table = w.table.as_slice();
        let temp = self.temp.as_deref();
        let att = |i: usize| self.attached.as_slice().get(i).map(|a| &*a.conn);
        let d = if db == super::attach::TEMP_DB {
            temp.and_then(|c| Side::of(c, table))
        } else {
            att(db).and_then(|c| Side::of(c, table))
        };
        let s = match from {
            0 => Side::of(self, name),
            1 => temp.and_then(|c| Side::of(c, name)),
            i => att(usize::from(i) - 2).and_then(|c| Side::of(c, name)),
        };
        rowwise(&d?, &s?, w.conflict)
    }

    /// Whether the INSERT `plan` is handed the rows of a whole table it
    /// checks no foreign key for (`Rowwise::Free`; triggers apart).
    #[cfg(feature = "foreign_keys")]
    pub(super) fn fk_free(&self, plan: &Plan) -> bool {
        let Plan::Insert { root, select, .. } = plan else {
            return false;
        };
        #[cfg(feature = "attach")]
        let free = self.fk.free
            || select.as_ref().is_some_and(|p| {
                let k = p
                    .sources
                    .as_slice()
                    .first()
                    .map_or(0, |f| usize::from(f.ext));
                let ext = self.ext.borrow();
                (ext.as_slice().get(k.wrapping_sub(1))).is_some_and(|e| e.free)
            });
        #[cfg(not(feature = "attach"))]
        let free = {
            let _ = select;
            self.fk.free
        };
        #[cfg(feature = "triggers")]
        let free = free && !self.in_program();
        free && (self.catalog.tables.iter())
            .find(|t| t.root == *root)
            .is_some_and(|t| self.may_copy(t))
    }
}

impl<S: Storage> Statement<'_, S> {
    /// Whether the INSERT fires triggers. (Its table may have others.)
    #[cfg(feature = "triggers")]
    pub(super) fn insert_fires(&self) -> bool {
        use crate::sql::ast::{TrigEvent::Insert, TrigTime};
        self.fires(TrigTime::Before, Insert) || self.fires(TrigTime::After, Insert)
    }

    /// The rowids another database's rows keep (`ExtTab::keep`), when they
    /// were not handed over with the rows.
    #[cfg(feature = "attach")]
    async fn load_kept(&mut self) -> Result<(), S::Error> {
        let Plan::Insert {
            select: Some(p), ..
        } = &self.plan
        else {
            return Ok(());
        };
        let [from] = p.sources.as_slice() else {
            return Ok(());
        };
        let k = usize::from(from.ext).wrapping_sub(1);
        if !(self.conn.ext.borrow().as_slice().get(k)).is_some_and(|e| e.keep) {
            return Ok(());
        }
        let from = from.clone();
        let rows = self.scan_ext(&from).await?;
        self.kept = rows.iter().rev().filter_map(|(_, r)| *r).collect();
        Ok(())
    }

    /// Whether the table rooted at `root` holds no row.
    async fn is_empty(&mut self, root: u32) -> Result<bool, S::Error> {
        let mut buf = AVec::new();
        let row = ScanCursor::new(root)
            .next_row_into(&mut self.conn.pager, &mut buf)
            .await?;
        Ok(row.is_none())
    }

    /// Run the INSERT as the copy `x`. `false`: it is none, and nothing was
    /// written; its rows go in one by one, under the rowids `kept` holds.
    pub(super) async fn transfer(&mut self, x: Option<Transfer>) -> Result<bool, S::Error> {
        let Some(x) = x else {
            #[cfg(feature = "attach")]
            self.load_kept().await?;
            if !self.kept.is_empty() {
                let Plan::Insert { root, .. } = &self.plan else {
                    return Ok(false);
                };
                let root = *root;
                let t = self.conn.catalog.tables.iter().find(|t| t.root == root);
                let may = t.is_some_and(|t| self.conn.may_copy(t));
                #[cfg(feature = "triggers")]
                let may = may && !self.insert_fires();
                if !may || !self.is_empty(root).await? {
                    self.kept.clear();
                }
                #[cfg(feature = "foreign_keys")]
                if !self.kept.is_empty() {
                    self.fk = None;
                }
            }
            return Ok(false);
        };
        if x.empty && !self.is_empty(x.to).await? {
            return Ok(false);
        }
        #[cfg(feature = "attach")]
        if let At::Att(i) = x.at
            && self.conn.explicit_txn
            && let Some(a) = self.conn.attached.as_slice().get(i)
        {
            a.used.set(true);
        }
        let mut buf = AVec::new();
        #[cfg(feature = "without_rowid")]
        let rows = !self.conn.pager.wr.is_raw(x.to);
        #[cfg(not(feature = "without_rowid"))]
        let rows = true;
        if rows {
            let mut cur = ScanCursor::new(x.from);
            while let Some(id) = on_src!(self, x.at, |p| cur.next_row_into(p, &mut buf)) {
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
            let keys = on_src!(self, x.at, |p| btree::index_payloads(p, *from));
            let pager = &mut self.conn.pager;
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
