//! Running a query over its phrases' doclists: `fts3EvalNextRow`,
//! `fts3EvalTestExpr` and the statistics `matchinfo()` reads. The
//! pin's cursor state is kept as it is, because what `matchinfo`'s
//! `x` counts depends on it.

use super::doclist::{Corrupt, Rows, order};
use super::expr::{Expr, Kind};
use crate::arena::AVec;
use alloc::rc::Rc;
use core::cell::RefCell;
use core::cmp::Ordering;

/// What a phrase matches.
#[derive(Debug, Clone, Default)]
pub struct Leaf {
    /// The rows of the tokens read from the index at the start.
    pub rows: Rc<Rows>,
    /// With deferred tokens (`fts3EvalSelectDeferred`): the rows of
    /// the whole phrase, looked up per candidate row.
    pub full: Option<Rc<Rows>>,
    /// Every token is deferred.
    pub deferred: bool,
    /// The pin reads it from the index a row at a time
    /// (`Fts3Phrase::bIncr`) until something needs it whole.
    pub incr: bool,
}

/// How the pin holds a phrase's doclist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    /// Read a row at a time.
    Incr,
    Whole,
    /// `offsets()` met it read a row at a time and at its end, and
    /// marked it whole without reading it (`fts3ExprRestartIfCb`): the
    /// phrase has no rows from then on.
    Lost,
}

/// A query with its doclists.
#[derive(Debug, Clone)]
pub struct Query {
    pub expr: Expr,
    /// By node (empty for operators).
    pub leaves: AVec<Leaf>,
    /// Per node, `Fts3Expr::bDeferred`.
    deferred: AVec<bool>,
    /// Per node.
    held: RefCell<AVec<Held>>,
    /// The phrases `offsets()` moved back to the row it was called
    /// for (`sqlite3Fts3MsrCancel`), which have all their positions
    /// there again, not those NEAR left.
    fresh: RefCell<Option<(i64, AVec<usize>)>>,
    /// Any token is deferred (`Fts3Cursor::pDeferred`).
    any: bool,
    /// The doclists' order, and the cursor's.
    pub desc_idx: bool,
    pub desc: bool,
}

/// The current position list of a phrase.
#[derive(Debug, Clone, Default)]
enum List {
    #[default]
    None,
    /// Entry `i` of the phrase's rows (or of its full rows).
    At(bool, usize),
    /// Trimmed by NEAR.
    Own(AVec<i64>),
}

/// A node's state (`Fts3Expr`, `Fts3Doclist`).
#[derive(Debug, Clone, Default)]
struct Node {
    docid: i64,
    eof: bool,
    start: bool,
    /// The rows stepped over.
    next: usize,
    list: List,
    /// What NEAR last left of the row's positions. The pin trims the
    /// index's own page in memory, so reading it again finds this.
    left: Option<AVec<i64>>,
}

/// The cursor (`Fts3Cursor`).
#[derive(Debug, Clone)]
pub struct Cursor {
    nodes: AVec<Node>,
    pub eof: bool,
    /// The current row (`iPrevId`).
    pub docid: i64,
}

type Res<T> = Result<T, Corrupt>;

impl Query {
    #[must_use]
    pub fn new(expr: Expr, leaves: AVec<Leaf>, desc_idx: bool, desc: bool) -> Self {
        let any = leaves.iter().any(|l| l.full.is_some());
        let mut q = Self {
            deferred: AVec::filled(false, expr.nodes.len()),
            fresh: RefCell::default(),
            held: RefCell::new(
                leaves
                    .iter()
                    .map(|l| if l.incr { Held::Incr } else { Held::Whole })
                    .collect(),
            ),
            expr,
            leaves,
            any,
            desc_idx,
            desc,
        };
        if any {
            q.mark(q.expr.root);
        }
        q
    }

    fn mark(&mut self, n: usize) -> bool {
        let d = match self.expr.nodes[n].kids {
            Some((l, r)) => {
                let l = self.mark(l);
                self.mark(r) && l
            }
            None => self.leaves[n].deferred,
        };
        self.deferred[n] = d;
        d
    }

    #[must_use]
    pub fn start(&self) -> Cursor {
        Cursor {
            nodes: AVec::filled(Node::default(), self.expr.nodes.len()),
            eof: false,
            docid: 0,
        }
    }

    fn is_held(&self, n: usize, h: Held) -> bool {
        self.held
            .try_borrow()
            .is_ok_and(|v| v.as_slice().get(n) == Some(&h))
    }

    /// `f` of how each phrase under `n` read a row at a time is held.
    fn hold(&self, n: usize, f: impl Fn(usize) -> Held) {
        if let Ok(mut v) = self.held.try_borrow_mut() {
            for p in self.expr.phrases(n).iter() {
                if let Some(h) = v.as_mut_slice().get_mut(*p)
                    && *h == Held::Incr
                {
                    *h = f(*p);
                }
            }
        }
    }

    /// What `offsets()` does first (`fts3ExprRestartIfCb`).
    pub fn cancel(&self, c: &Cursor) {
        let live: AVec<usize> = self
            .expr
            .phrases(self.expr.root)
            .iter()
            .filter(|p| self.is_held(**p, Held::Incr) && !c.nodes[**p].eof)
            .copied()
            .collect();
        if !live.is_empty()
            && let Ok(mut f) = self.fresh.try_borrow_mut()
        {
            *f = Some((c.docid, live));
        }
        self.hold(self.expr.root, |p| {
            if c.nodes[p].eof {
                Held::Lost
            } else {
                Held::Whole
            }
        });
    }

    /// Match the row again (`sqlite3Fts3EvalTestDeferred`), as
    /// `matchinfo()` does when its request changes.
    pub fn retest(&self) {
        if let Ok(mut f) = self.fresh.try_borrow_mut() {
            *f = None;
        }
    }

    /// The positions of phrase `n` on the current row.
    fn here(&self, c: &Cursor, n: usize) -> Res<Option<AVec<i64>>> {
        let fresh = self.fresh.try_borrow().is_ok_and(|f| {
            f.as_ref()
                .is_some_and(|(id, v)| *id == c.docid && v.as_slice().contains(&n))
        });
        if !fresh {
            return self.list(c, n);
        }
        // (A phrase of several tokens is joined in a copy.)
        if let Some(v) = &c.nodes[n].left
            && self.ntoken(n) == 1
        {
            return Ok(Some(v.clone()));
        }
        let rows = &self.leaves[n].rows;
        rows.find(c.nodes[n].docid, self.desc_idx)
            .map(|i| rows.list(i))
            .transpose()
    }

    fn cmp(&self, a: i64, b: i64) -> Ordering {
        order(self.desc, a, b)
    }

    fn is_near(&self, n: usize) -> bool {
        matches!(self.expr.nodes[n].kind, Kind::Near(_))
    }

    /// `n` is the top of a NEAR chain.
    fn near_top(&self, n: usize) -> bool {
        self.is_near(n) && !self.expr.nodes[n].parent.is_some_and(|p| self.is_near(p))
    }

    /// The phrase a chain link ends in: `n`'s right operand, or `n`.
    fn link(&self, n: usize) -> usize {
        self.expr.nodes[n].kids.map_or(n, |k| k.1)
    }

    fn ntoken(&self, n: usize) -> i64 {
        match &self.expr.nodes[n].kind {
            Kind::Phrase(t, _) => t.len() as i64,
            _ => 0,
        }
    }

    /// `fts3EvalNextRow`.
    fn next_row(&self, c: &mut Cursor, n: usize) {
        if c.nodes[n].eof {
            return;
        }
        c.nodes[n].start = true;
        let Some((l, r)) = self.expr.nodes[n].kids else {
            let rows = &self.leaves[n].rows;
            let len = if self.is_held(n, Held::Lost) {
                0
            } else {
                rows.ids.len()
            };
            let s = &mut c.nodes[n];
            if s.next >= len {
                s.eof = true;
                s.list = List::None;
                return;
            }
            let i = if self.desc == self.desc_idx {
                s.next
            } else {
                len - 1 - s.next
            };
            s.next += 1;
            s.docid = rows.ids[i];
            s.list = List::At(false, i);
            s.left = None;
            return;
        };
        let (id, eof) = match self.expr.nodes[n].kind {
            Kind::Not => {
                if !c.nodes[r].start {
                    self.next_row(c, r);
                }
                self.next_row(c, l);
                while !c.nodes[l].eof
                    && !c.nodes[r].eof
                    && self.cmp(c.nodes[l].docid, c.nodes[r].docid).is_gt()
                {
                    self.next_row(c, r);
                }
                (c.nodes[l].docid, c.nodes[l].eof)
            }
            Kind::Or => {
                let o = self.cmp(c.nodes[l].docid, c.nodes[r].docid);
                if c.nodes[r].eof || (!c.nodes[l].eof && o.is_lt()) {
                    self.next_row(c, l);
                } else if c.nodes[l].eof || o.is_gt() {
                    self.next_row(c, r);
                } else {
                    self.next_row(c, l);
                    self.next_row(c, r);
                }
                let (a, b) = (&c.nodes[l], &c.nodes[r]);
                let first = b.eof || (!a.eof && self.cmp(a.docid, b.docid).is_lt());
                (if first { a.docid } else { b.docid }, a.eof && b.eof)
            }
            _ if self.deferred[l] || self.deferred[r] => {
                let k = if self.deferred[l] { r } else { l };
                self.next_row(c, k);
                (c.nodes[k].docid, c.nodes[k].eof)
            }
            _ => {
                self.next_row(c, l);
                self.next_row(c, r);
                while !c.nodes[l].eof && !c.nodes[r].eof {
                    match self.cmp(c.nodes[l].docid, c.nodes[r].docid) {
                        Ordering::Equal => break,
                        Ordering::Less => self.next_row(c, l),
                        Ordering::Greater => self.next_row(c, r),
                    }
                }
                let eof = c.nodes[l].eof || c.nodes[r].eof;
                if eof && self.is_near(n) {
                    c.nodes[l].eof = true;
                    c.nodes[r].eof = true;
                }
                (c.nodes[l].docid, eof)
            }
        };
        c.nodes[n].docid = id;
        c.nodes[n].eof = eof;
    }

    /// The positions a phrase now has.
    fn list(&self, c: &Cursor, n: usize) -> Res<Option<AVec<i64>>> {
        Ok(match &c.nodes[n].list {
            List::None => None,
            List::Own(v) => Some(v.clone()),
            List::At(full, i) => {
                let l = &self.leaves[n];
                let rows = l.full.as_ref().filter(|_| *full).unwrap_or(&l.rows);
                Some(rows.list(*i)?)
            }
        })
    }

    /// `fts3EvalNearTrim`: the positions of phrase `n` near `other`'s,
    /// which `len` tokens end at. False when none is.
    fn trim(&self, c: &mut Cursor, n: usize, other: usize, near: i32) -> Res<bool> {
        let (Some(o), Some(v)) = (self.list(c, other)?, self.list(c, n)?) else {
            return Ok(false);
        };
        let after = i64::from(near) + self.ntoken(n);
        let before = i64::from(near) + self.ntoken(other);
        let o = o.as_slice();
        let keep: AVec<i64> = v
            .iter()
            .filter(|p| {
                // The nearest of the other's positions on each side.
                let i = o.partition_point(|x| *x < **p);
                let same = |x: &&i64| **x >> 32 == **p >> 32;
                let l = o[..i].last().filter(same).is_some_and(|x| *p - x <= after);
                let j = i + usize::from(o.get(i) == Some(*p));
                l || o.get(j).filter(same).is_some_and(|x| x - *p <= before)
            })
            .copied()
            .collect();
        let hit = !keep.is_empty();
        if hit {
            c.nodes[n].left = Some(keep.clone());
            c.nodes[n].list = List::Own(keep);
        }
        Ok(hit)
    }

    /// `fts3EvalNearTest` of the chain under `top`.
    fn near_test(&self, c: &mut Cursor, top: usize) -> Res<bool> {
        // The phrases left to right, and the distance before each.
        let mut chain = AVec::new();
        let mut n = top;
        while let (Some((l, r)), Kind::Near(d)) =
            (self.expr.nodes[n].kids, &self.expr.nodes[n].kind)
        {
            chain.push((r, *d));
            n = l;
        }
        chain.push((n, 0));
        for w in (1..chain.len()).rev() {
            let (p, d) = chain[w - 1];
            if !self.trim(c, p, chain[w].0, d)? {
                return Ok(false);
            }
        }
        for w in 1..chain.len() {
            if !self.trim(c, chain[w].0, chain[w - 1].0, chain[w - 1].1)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `fts3EvalTestExpr`: whether the current row matches `n`.
    fn test(&self, c: &mut Cursor, n: usize) -> Res<bool> {
        let Some((l, r)) = self.expr.nodes[n].kids else {
            let leaf = &self.leaves[n];
            let on = c.nodes[n].docid == c.docid;
            let has = !matches!(c.nodes[n].list, List::None);
            if self.any && (leaf.deferred || (on && has)) {
                if let Some(f) = &leaf.full {
                    c.nodes[n].list = f
                        .find(c.docid, self.desc_idx)
                        .map_or(List::None, |i| List::At(true, i));
                }
                c.nodes[n].docid = c.docid;
                return Ok(!matches!(c.nodes[n].list, List::None));
            }
            return Ok(!c.nodes[n].eof && on && has);
        };
        Ok(match self.expr.nodes[n].kind {
            Kind::Or => {
                let a = self.test(c, l)?;
                self.test(c, r)? || a
            }
            Kind::Not => self.test(c, l)? && !self.test(c, r)?,
            _ => {
                let top = self.near_top(n);
                let hit = self.test(c, l)? && self.test(c, r)? && (!top || self.near_test(c, n)?);
                if !hit && top {
                    let mut x = Some(n);
                    while let Some(k) = x {
                        let p = self.link(k);
                        if c.nodes[p].docid == c.docid {
                            c.nodes[p].list = List::None;
                        }
                        x = self.expr.nodes[k].kids.map(|k| k.0);
                    }
                }
                hit
            }
        })
    }

    /// `fts3EvalNext`: move to the next matching row.
    ///
    /// # Errors
    /// A malformed doclist.
    pub fn next(&self, c: &mut Cursor) -> Res<()> {
        let root = self.expr.root;
        loop {
            self.next_row(c, root);
            c.eof = c.nodes[root].eof;
            c.docid = c.nodes[root].docid;
            if c.eof || self.test(c, root)? {
                return Ok(());
            }
        }
    }

    /// `fts3EvalRestart`.
    fn restart(&self, c: &mut Cursor, n: usize) {
        c.nodes[n] = Node::default();
        if let Some((l, r)) = self.expr.nodes[n].kids {
            self.restart(c, l);
            self.restart(c, r);
        }
    }

    /// `sqlite3Fts3EvalPhraseStats` for each phrase: per column, its
    /// hits in all rows and the rows with a hit. `c` is the cursor at
    /// the row `matchinfo` was first called for; `ndoc` the rows of
    /// the table.
    ///
    /// # Errors
    /// A malformed doclist.
    pub fn stats(&self, c: &Cursor, ncol: usize, ndoc: i64) -> Res<AVec<AVec<(u32, u32)>>> {
        let mut c = c.clone();
        let mut done: AVec<Option<AVec<(u32, u32)>>> = AVec::filled(None, self.expr.nodes.len());
        let mut out = AVec::new();
        for p in self.expr.phrases(self.expr.root).iter() {
            let up = self.expr.nodes[*p].parent;
            if self.deferred[*p] && !up.is_some_and(|u| self.is_near(u)) {
                out.push(AVec::filled((ndoc as u32, ndoc as u32), ncol));
                continue;
            }
            if done[*p].is_none() {
                self.gather(&mut c, *p, ncol, &mut done)?;
            }
            out.push(done[*p].clone().unwrap_or_default());
        }
        Ok(out)
    }

    /// `fts3EvalGatherStats`.
    fn gather(
        &self,
        c: &mut Cursor,
        phrase: usize,
        ncol: usize,
        done: &mut AVec<Option<AVec<(u32, u32)>>>,
    ) -> Res<()> {
        let mut root = phrase;
        while let Some(p) = self.expr.nodes[root].parent
            && (self.is_near(p) || self.deferred[root])
        {
            root = p;
        }
        let (prev, id, eof) = (c.docid, c.nodes[root].docid, c.nodes[root].eof);
        let phrases = self.expr.phrases(root);
        for p in phrases.iter() {
            done[*p] = Some(AVec::filled((0, 0), ncol));
        }
        self.hold(root, |_| Held::Whole);
        self.restart(c, root);
        loop {
            loop {
                self.next_row(c, root);
                c.docid = c.nodes[root].docid;
                if c.nodes[root].eof || !self.is_near(root) || self.test(c, self.expr.root)? {
                    break;
                }
            }
            if c.nodes[root].eof {
                break;
            }
            for p in phrases.iter() {
                let Some(v) = self.list(c, *p)? else {
                    continue;
                };
                let mut last = -1;
                for x in v.iter() {
                    let col = x >> 32;
                    if let Some(m) = done[*p]
                        .as_mut()
                        .and_then(|d| d.as_mut_slice().get_mut(col as usize))
                    {
                        m.0 = m.0.wrapping_add(1);
                        m.1 = m.1.wrapping_add(u32::from(col != last));
                    }
                    last = col;
                }
            }
        }
        c.docid = prev;
        if eof {
            c.nodes[root].eof = true;
            return Ok(());
        }
        self.restart(c, root);
        loop {
            self.next_row(c, root);
            if c.nodes[root].eof {
                return Err(Corrupt);
            }
            if c.nodes[root].docid == id {
                return Ok(());
            }
        }
    }

    /// Whether phrase `n` is counted by `matchinfo`'s `y` and `b`: it
    /// and every node above it are at the current row
    /// (`fts3ExprLHitGather`).
    #[must_use]
    pub fn on_row(&self, c: &Cursor, n: usize) -> bool {
        let mut x = Some(n);
        while let Some(k) = x {
            if c.nodes[k].eof || c.nodes[k].docid != c.docid {
                return false;
            }
            x = self.expr.nodes[k].parent;
        }
        true
    }

    /// The current positions of phrase `n` (`doclist.pList`).
    ///
    /// # Errors
    /// A malformed position list.
    pub fn positions(&self, c: &Cursor, n: usize) -> Res<AVec<i64>> {
        Ok(self.here(c, n)?.unwrap_or_default())
    }

    /// `sqlite3Fts3EvalPhrasePoslist`: the offsets of phrase `n` in
    /// column `col` of the current row.
    ///
    /// # Errors
    /// A malformed position list.
    pub fn poslist(&self, c: &Cursor, n: usize, col: usize) -> Res<AVec<i64>> {
        let list = if c.nodes[n].docid == c.docid && !c.nodes[n].eof {
            self.here(c, n)?
        } else {
            self.or_list(c, n)?
        };
        Ok(list
            .unwrap_or_default()
            .iter()
            .filter(|p| **p >> 32 == col as i64)
            .map(|p| p & 0xffff_ffff)
            .collect())
    }

    /// The positions of a phrase under an OR whose own cursor is not
    /// at the current row: those of its whole NEAR chain's rows.
    fn or_list(&self, c: &Cursor, n: usize) -> Res<Option<AVec<i64>>> {
        let (mut or, mut near) = (false, n);
        let mut x = self.expr.nodes[n].parent;
        while let Some(p) = x {
            or |= matches!(self.expr.nodes[p].kind, Kind::Or);
            if self.is_near(p) {
                near = p;
            }
            x = self.expr.nodes[p].parent;
        }
        if !or {
            return Ok(None);
        }
        let mut run = near;
        while let Some(p) = self.expr.nodes[run].parent
            && self.deferred[run]
        {
            run = p;
        }
        if self.is_held(n, Held::Incr) {
            self.hold(run, |_| Held::Whole);
        }
        let mut x = Some(near);
        while let Some(k) = x {
            let p = self.link(k);
            if self.is_held(p, Held::Lost)
                || self.leaves[p].rows.find(c.docid, self.desc_idx).is_none()
            {
                return Ok(None);
            }
            x = self.expr.nodes[k].kids.map(|k| k.0);
        }
        let rows = &self.leaves[n].rows;
        rows.find(c.docid, self.desc_idx)
            .map(|i| rows.list(i))
            .transpose()
    }
}
