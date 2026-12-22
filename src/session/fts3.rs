//! FTS3 / FTS4 in the session (leaf `fts4`, issue #62): the pin's
//! `fts3.c` and `fts3_write.c` over `crate::fts3`'s index core.
//!
//! - **The index** (`Connection`): the pending terms of the open
//!   transaction ([`Ft3`], in the table's [`FtState`]) become a
//!   level-0 segment where the pin flushes them — at commit, at each
//!   savepoint, when a docid runs backwards or the language changes,
//!   and past 1 MiB; sixteen segments of a level merge into one of
//!   the next; `automerge` and `merge=X,Y` merge by steps.
//! - **Writes** (`xUpdate`): content, docsize and totals rows, the
//!   terms of each row's tokens, the special INSERT commands.
//! - **Reads** (`xFilter`): each query token's doclist, merged over
//!   the segments and pending terms, then `crate::fts3::eval`'s
//!   cursor over them; docid lookups and scans of the content;
//!   `fts4aux` and `fts3tokenize` rows.
//!
//! Everything a shadow table holds is what the pin would have written:
//! a file moves between the two in the middle of a merge.

use super::fts5::{
    FtState, Work, binary_orders, corrupt, field, ft_err, quote_dq, quote_sq, rowid_cmp,
};
use super::*;
use crate::fts3::aux::{AuxRow, AuxTab};
use crate::fts3::config::Config;
use crate::fts3::doclist::{Corrupt, Rows, get_varint};
use crate::fts3::eval::{Leaf, Query};
use crate::fts3::expr::{Expr as Ft3Expr, ExprErr, Kind, Token};
use crate::fts3::seg::{self, IncrWriter, Pending, Seg, SegWriter};
use crate::fts5::aux::text_of;
use crate::func::int64_value;
use crate::vtab::{Op, VTab, VtSrc};
use alloc::rc::Rc;

/// `FTS3_MAX_PENDING_DATA`.
const MAX_PENDING: i64 = 1 << 20;
/// The `%_stat` rows.
const STAT_TOTALS: i64 = 0;
const STAT_HINT: i64 = 1;
const STAT_AUTOMERGE: i64 = 2;
/// `Fts3Table::nAutoincrmerge` before `%_stat` is read.
const AUTO_UNREAD: i64 = 0xff;

/// A boxed future of the module's: a statement's own, which awaits it,
/// keeps its size and its layout's depth.
type Fut<'x, T> = core::pin::Pin<Box<dyn core::future::Future<Output = T> + 'x>>;

type VRows = AVec<(AVec<OwnedValue>, Option<i64>)>;

fn logic<E>() -> Error<E> {
    ft_err(SchemaKind::Fts5Command)
}

fn constraint<E>() -> Error<E> {
    ft_err(SchemaKind::Fts4Constraint)
}

/// An index-core result.
type Core<T> = core::result::Result<T, Corrupt>;

/// A core result as a statement's.
fn ck<T, E>(r: Core<T>) -> Result<T, E> {
    r.map_err(|_| corrupt())
}

fn blob(v: Option<&OwnedValue>) -> AVec<u8> {
    v.and_then(text_of).unwrap_or_default()
}

fn int(v: Option<&OwnedValue>) -> i64 {
    v.map_or(0, int64_value)
}

/// A `compress=` / `uncompress=` function's name as SQL: quoted unless
/// it is a plain name.
fn func_name(f: &[u8], out: &mut AVec<u8>) {
    if f.iter().all(|c| crate::fts3::tok::is_id_char(*c)) {
        out.extend_from_slice(f);
    } else {
        quote_dq(f, out);
    }
}

fn cstr(z: &[u8]) -> &[u8] {
    z.split(|c| *c == 0).next().unwrap_or(&[])
}

/// An fts3 / fts4 table's pending terms (`Fts3Table`'s transaction
/// members).
#[derive(Debug, Clone, Default)]
pub(super) struct Ft3 {
    /// Per index.
    pend: AVec<Pending>,
    /// `nPendingData`.
    bytes: i64,
    docid: i64,
    langid: i32,
    del: bool,
    /// The leaves this transaction wrote.
    leaves: i64,
}

impl Ft3 {
    fn new(nindex: usize) -> Self {
        Self {
            pend: AVec::filled(Pending::default(), nindex),
            ..Self::default()
        }
    }

    /// `sqlite3Fts3PendingTermsClear`.
    pub(super) fn clear(&mut self) {
        self.pend = AVec::filled(Pending::default(), self.pend.len());
        self.bytes = 0;
    }

    /// Whether a savepoint flushes.
    pub(super) fn dirty(&self) -> bool {
        self.pend.as_slice().first().is_some_and(|p| !p.is_empty())
    }
}

/// The B-trees that hold a table's segments.
#[derive(Clone, Copy)]
struct Dir {
    segments: u32,
    segdir: u32,
    /// `%_segdir`'s `PRIMARY KEY(level, idx)`.
    key: u32,
    /// `nNodeSize`.
    node: usize,
}

/// The shadow tables of one fts3 / fts4 table.
#[derive(Clone)]
pub(super) struct Tab3 {
    name: AVec<u8>,
    cfg: Rc<Config>,
    dir: Dir,
    content: Option<u32>,
    docsize: Option<u32>,
    stat: Option<u32>,
}

/// A `%_segdir` row.
#[derive(Clone)]
struct SegRow {
    rowid: i64,
    level: i64,
    idx: i64,
    start: i64,
    leaf_end: i64,
    end: OwnedValue,
    root: AVec<u8>,
}

impl SegRow {
    fn seg(&self, age: usize) -> Core<Seg> {
        Seg::new(
            age,
            self.start,
            self.leaf_end,
            int64_value(&self.end),
            self.root.as_slice(),
        )
    }

    /// The last block and leaf bytes of `end_block`.
    fn extent(&self) -> (i64, i64) {
        seg::end_block(blob(Some(&self.end)).as_slice())
    }
}

/// `nLeafData` beside the last block (`fts3WriteSegdir`).
fn end_value(end: i64, size: i64) -> OwnedValue {
    if size == 0 {
        return OwnedValue::Integer(end);
    }
    let mut t = AVec::new();
    crate::record::render_int(end, &mut t);
    t.push(b' ');
    crate::record::render_int(size, &mut t);
    OwnedValue::Text(t)
}

/// Segments read together (`Fts3MultiSegReader`), the newest first.
#[derive(Default)]
struct Multi {
    segs: AVec<Seg>,
    /// Those at the current term.
    cur: AVec<usize>,
    term: AVec<u8>,
    started: bool,
}

/// What a multi-segment read is for.
#[derive(Clone, Copy)]
enum Want<'a> {
    /// Every term.
    All,
    Term(&'a [u8]),
    Prefix(&'a [u8]),
    /// The terms from one on.
    From(&'a [u8]),
}

impl<S: Storage> Connection<S> {
    // -----------------------------------------------------------
    // The definition
    // -----------------------------------------------------------

    /// `tab` with its columns: a `content=` table that names none has
    /// the content table's, read when it is first used, as the pin's
    /// xConnect reads them.
    pub(super) fn ft3_complete(&self, name: &[u8], tab: VTab) -> Result<VTab, S::Error> {
        self.ft3_connect(name, tab)?
            .map_err(|m| self.ft3_note(&[m.as_slice()]))
    }

    /// `ft3_complete`, a refusal's message returned instead of noted.
    pub(super) fn ft3_connect(
        &self,
        name: &[u8],
        mut tab: VTab,
    ) -> Result<core::result::Result<VTab, AVec<u8>>, S::Error> {
        let Some(cfg) = tab.fts3.as_deref().filter(|c| c.auto_cols) else {
            return Ok(Ok(tab));
        };
        let mut cfg = cfg.clone();
        let from = cfg.content.clone().unwrap_or_default();
        let ca = &self.catalog_arena;
        if self
            .catalog
            .find_vtab(ca, from.as_slice())
            .is_some_and(|v| {
                v.tab
                    .as_ref()
                    .is_ok_and(|t| t.fts3.as_deref().is_some_and(|c| c.auto_cols))
            })
        {
            return Ok(Err(message(&[
                b"vtable constructor called recursively: ",
                name,
            ])));
        }
        let mut sql = copy_vec(b"SELECT * FROM ");
        quote_dq(from.as_slice(), &mut sql);
        let arena = Arena::new(crate::error::Scope::Statement, 0, 1 << 20);
        let Ast::Select(sel) = crate::sql::parse::<S::Error>(sql.as_slice(), &arena, self.lim())?
        else {
            return Err(logic());
        };
        let Ok(plan) = self.plan_subquery(&sel, &arena, &[]) else {
            return Ok(Err(message(&[b"no such table: main.", from.as_slice()])));
        };
        if let Err(e) = cfg.set_columns(plan.result_names) {
            return Ok(Err(e.0));
        }
        if tab.fts3_declare(name, cfg).is_err() {
            return Ok(Err(message(&[b"vtable constructor failed: ", name])));
        }
        Ok(Ok(tab))
    }

    /// The error a definition or query makes, its message noted.
    fn ft3_note(&self, parts: &[&[u8]]) -> Error<S::Error> {
        self.env.notes.note(SchemaKind::Fts4Definition, parts);
        ft_err(SchemaKind::Fts4Definition)
    }

    /// Note the message of a refused `CREATE VIRTUAL TABLE` (the
    /// catalog keeps only the error's kind).
    pub(super) fn ft3_explain(&self, m: crate::vtab::Module, name: &[u8], args: &[&[u8]]) {
        if let Err(z) = m.fts3_check(name, args) {
            let _ = self.ft3_note(&[z.as_slice()]);
        }
    }

    /// The shadow tables of table `name`.
    fn ft3_tab(&self, name: &[u8], cfg: &Config) -> Result<Tab3, S::Error> {
        let root = |sfx: &[u8]| {
            let mut n = copy_vec(name);
            n.extend_from_slice(sfx);
            self.catalog
                .find(&self.catalog_arena, n.as_slice())
                .map(|t| t.root)
        };
        let need = |sfx: &[u8]| root(sfx).ok_or(logic());
        Ok(Tab3 {
            name: copy_vec(name),
            cfg: Rc::new(cfg.clone()),
            dir: self.ft3_dir(name)?,
            content: if cfg.content.is_none() {
                Some(need(b"_content")?)
            } else {
                None
            },
            docsize: if cfg.docsize {
                Some(need(b"_docsize")?)
            } else {
                None
            },
            stat: if cfg.fts4 {
                Some(need(b"_stat")?)
            } else {
                root(b"_stat")
            },
        })
    }

    fn ft3_dir(&self, name: &[u8]) -> Result<Dir, S::Error> {
        let ca = &self.catalog_arena;
        let of = |sfx: &[u8]| {
            let mut n = copy_vec(name);
            n.extend_from_slice(sfx);
            n
        };
        let segdir = of(b"_segdir");
        Ok(Dir {
            segments: self
                .catalog
                .find(ca, of(b"_segments").as_slice())
                .ok_or(logic())?
                .root,
            segdir: self
                .catalog
                .find(ca, segdir.as_slice())
                .ok_or(logic())?
                .root,
            key: self
                .catalog
                .indexes_for(ca, segdir.as_slice())
                .next()
                .ok_or(logic())?
                .root,
            node: (self.pager.page_size() as usize).saturating_sub(seg::NODE_SLACK),
        })
    }

    /// The table a state belongs to.
    async fn ft3_resolve(&self, name: &[u8]) -> Result<Option<Tab3>, S::Error> {
        let Some(Ok(vt)) = self
            .catalog
            .find_vtab(&self.catalog_arena, name)
            .map(|v| v.tab.clone())
        else {
            return Ok(None);
        };
        match self.ft3_complete(name, vt)?.fts3 {
            Some(cfg) => Ok(Some(self.ft3_tab(name, &cfg)?)),
            None => Ok(None),
        }
    }

    /// Take table `t`'s transaction state (`ft_take`).
    fn ft3_take(&mut self, t: &Tab3, sp: usize) -> FtState {
        let mut st = self.ft_take(t.name.as_slice(), crate::fts5::Detail::Full, sp);
        st.three
            .get_or_insert_with(|| Box::new(Ft3::new(t.cfg.nindex())));
        st
    }

    // -----------------------------------------------------------
    // Shadow-table access
    // -----------------------------------------------------------

    /// `REPLACE INTO` the rowid table at `root`: like any INSERT it
    /// sets `last_insert_rowid()`.
    async fn ft3_put(&mut self, root: u32, k: i64, vals: &[Value<'_>]) -> Result<(), S::Error> {
        self.env.nested(1);
        self.env.last_rowid.set(k);
        self.ft_put(root, k, vals).await
    }

    async fn ft3_del(&mut self, root: u32, k: i64) -> Result<(), S::Error> {
        let hit = btree::btree_delete(&mut self.pager, root, k).await?;
        self.env.nested(i64::from(hit));
        Ok(())
    }

    /// Delete every row of a table or index (`OP_Clear`).
    async fn ft3_clear(&mut self, root: u32, index: bool) -> Result<(), S::Error> {
        let pages = if index {
            btree::collect_index_pages(&mut self.pager, root).await?
        } else {
            let mut cur = ScanCursor::new(root);
            let mut buf = AVec::new();
            let mut n = 0;
            while cur
                .next_row_into(&mut self.pager, &mut buf)
                .await?
                .is_some()
            {
                n += 1;
            }
            self.env.nested(n);
            btree::collect_table_pages(&mut self.pager, root).await?
        };
        for p in pages.iter().filter(|p| **p != root) {
            self.pager.free_page(*p).await?;
        }
        if index {
            // (A live root: a rollback needs its old image, which
            // `create_empty_index_root` does not keep.)
            self.pager.dirty_page(root).await?;
            btree::create_empty_index_root(&mut self.pager, root).await
        } else {
            btree::create_empty_root(&mut self.pager, root).await
        }
    }

    /// `%_segments` block `n` (`sqlite3Fts3ReadBlock`).
    async fn ft3_block(&mut self, d: Dir, n: i64) -> Result<AVec<u8>, S::Error> {
        let p = btree::seek_rowid(&mut self.pager, d.segments, n).await?;
        match field::<S::Error>(p.ok_or(corrupt())?.as_slice(), 1)? {
            OwnedValue::Blob(b) | OwnedValue::Text(b) => Ok(b),
            _ => Err(corrupt()),
        }
    }

    async fn ft3_blocks(&mut self, d: Dir, w: &[(i64, AVec<u8>)]) -> Result<(), S::Error> {
        for (n, b) in w {
            self.ft3_put(d.segments, *n, &[Value::Null, Value::Blob(b.as_slice())])
                .await?;
        }
        Ok(())
    }

    /// Delete blocks `lo ..= hi`.
    async fn ft3_free(&mut self, d: Dir, lo: i64, hi: i64) -> Result<(), S::Error> {
        let mut gone = AVec::new();
        let mut cur = ScanCursor::from_rowid(d.segments, lo);
        let mut buf = AVec::new();
        while let Some(id) = cur.next_row_into(&mut self.pager, &mut buf).await? {
            if id > hi {
                break;
            }
            if id >= lo {
                gone.push(id);
            }
        }
        for id in gone.iter() {
            btree::btree_delete(&mut self.pager, d.segments, *id).await?;
        }
        self.env.nested(gone.len() as i64);
        Ok(())
    }

    /// `SQL_NEXT_SEGMENTS_ID`.
    async fn ft3_next_block(&mut self, d: Dir) -> Result<i64, S::Error> {
        Ok(btree::seek_max_rowid(&mut self.pager, d.segments)
            .await?
            .map_or(1, |m| m.saturating_add(1)))
    }

    /// The `%_segdir` rows of levels `lo ..= hi`, by level and index.
    async fn ft3_rows(&mut self, d: Dir, lo: i64, hi: i64) -> Result<AVec<SegRow>, S::Error> {
        let orders = binary_orders(2);
        let mut probe = AVec::new();
        probe.push(btree::KeyPart::Val(OwnedValue::Integer(lo)));
        probe.push(btree::KeyPart::Min);
        probe.push(btree::KeyPart::Min);
        let mut cur =
            btree::IndexCursor::seek(&mut self.pager, d.key, orders.as_slice(), probe.as_slice())
                .await?;
        let mut out = AVec::new();
        while let Some(e) = cur.next_entry(&mut self.pager).await? {
            let level = int(e.values.as_slice().first());
            if level > hi {
                break;
            }
            let rowid = e.rowid::<S::Error>()?;
            let p = btree::seek_rowid(&mut self.pager, d.segdir, rowid)
                .await?
                .ok_or(corrupt())?;
            let v = crate::record::decode_record::<S::Error>(p.as_slice(), 6)?;
            let v: AVec<OwnedValue> = v.iter().map(|x| OwnedValue::from_value(*x)).collect();
            let v = v.as_slice();
            out.push(SegRow {
                rowid,
                level,
                idx: int(v.get(1)),
                start: int(v.get(2)),
                leaf_end: int(v.get(3)),
                end: v.get(4).cloned().unwrap_or(OwnedValue::Null),
                root: blob(v.get(5)),
            });
        }
        Ok(out)
    }

    /// Add or remove `r`'s `%_segdir` key.
    async fn ft3_key(&mut self, d: Dir, r: &SegRow, add: bool) -> Result<(), S::Error> {
        let mut k = AVec::new();
        encode_record(
            &[
                Value::Integer(r.level),
                Value::Integer(r.idx),
                Value::Integer(r.rowid),
            ],
            &mut k,
        );
        let orders = binary_orders(2);
        if add {
            btree::index_insert_core(&mut self.pager, d.key, k.as_slice(), orders.as_slice()).await
        } else {
            btree::index_delete_core(&mut self.pager, d.key, k.as_slice(), orders.as_slice())
                .await
                .map(|_| ())
        }
    }

    /// Write `%_segdir` row `r` in the table alone.
    async fn ft3_row_put(&mut self, d: Dir, r: &SegRow) -> Result<(), S::Error> {
        self.env.nested(1);
        let v = [
            Value::Integer(r.level),
            Value::Integer(r.idx),
            Value::Integer(r.start),
            Value::Integer(r.leaf_end),
            r.end.as_value(),
            Value::Blob(r.root.as_slice()),
        ];
        self.ft_put(d.segdir, r.rowid, &v).await
    }

    async fn ft3_row_del(&mut self, d: Dir, r: &SegRow) -> Result<(), S::Error> {
        self.ft3_key(d, r, false).await?;
        self.ft3_del(d.segdir, r.rowid).await
    }

    /// `REPLACE INTO %_segdir` (`fts3WriteSegdir`).
    async fn ft3_row_new(&mut self, d: Dir, mut r: SegRow) -> Result<(), S::Error> {
        // (The new rowid is chosen before the row in the way goes.)
        r.rowid = btree::new_rowid(&mut self.pager, d.segdir).await?;
        for old in self.ft3_rows(d, r.level, r.level).await?.iter() {
            if old.idx == r.idx {
                self.ft3_key(d, old, false).await?;
                btree::btree_delete(&mut self.pager, d.segdir, old.rowid).await?;
            }
        }
        self.env.last_rowid.set(r.rowid);
        self.ft3_key(d, &r, true).await?;
        self.ft3_row_put(d, &r).await
    }

    /// `%_stat` row `id`.
    async fn ft3_stat(&mut self, t: &Tab3, id: i64) -> Result<Option<OwnedValue>, S::Error> {
        let Some(root) = t.stat else {
            return Ok(None);
        };
        match btree::seek_rowid(&mut self.pager, root, id).await? {
            Some(p) => Ok(Some(field::<S::Error>(p.as_slice(), 1)?)),
            None => Ok(None),
        }
    }

    async fn ft3_stat_put(&mut self, t: &Tab3, id: i64, v: Value<'_>) -> Result<(), S::Error> {
        match t.stat {
            Some(root) => self.ft3_put(root, id, &[Value::Null, v]).await,
            None => Ok(()),
        }
    }

    // -----------------------------------------------------------
    // Reading segments
    // -----------------------------------------------------------

    /// Step `s` to its next term.
    async fn ft3_next(&mut self, d: Dir, s: &mut Seg) -> Result<(), S::Error> {
        while !ck(s.step())? {
            let b = self.ft3_block(d, s.cur + 1).await?;
            s.feed(b);
        }
        Ok(())
    }

    /// The leaf that can hold `term`, or the last that can hold a term
    /// it starts, in the segment under `root` (`fts3SelectLeaf`).
    async fn ft3_leaf(
        &mut self,
        d: Dir,
        root: &[u8],
        term: &[u8],
        last: bool,
    ) -> Result<i64, S::Error> {
        let mut node = copy_vec(root);
        let mut above = i64::MAX;
        loop {
            let (lo, hi, h) = ck(seg::children(node.as_slice(), term))?;
            let c = if last { hi } else { lo };
            if h >= above {
                return Err(corrupt());
            }
            if h == 1 {
                return Ok(c);
            }
            above = h;
            node = self.ft3_block(d, c).await?;
        }
    }

    /// The readers of the segments of levels `lo ..= hi`, and `pend`
    /// (`sqlite3Fts3SegReaderCursor`).
    async fn ft3_open(
        &mut self,
        d: Dir,
        lo: i64,
        hi: i64,
        pend: Option<&Pending>,
        want: Want<'_>,
    ) -> Result<Multi, S::Error> {
        let mut m = Multi::default();
        let (key, lookup) = match want {
            Want::All => (None, false),
            Want::Term(k) => (Some(k), true),
            Want::Prefix(k) | Want::From(k) => (Some(k), false),
        };
        if let Some(p) = pend {
            let l = p.select(key.unwrap_or(b""), !lookup);
            if !l.is_empty() {
                m.segs.push(Seg::pending(l));
            }
        }
        let mut rows = self.ft3_rows(d, lo, hi).await?;
        // The newest first: by level, then the largest index.
        crate::arena::sort_by(rows.as_mut_slice(), &mut |a, b| {
            a.level.cmp(&b.level).then(b.idx.cmp(&a.idx))
        });
        let n = rows.len();
        for (i, mut r) in rows.into_iter().enumerate() {
            if let Some(k) = key.filter(|_| r.start != 0) {
                let root = core::mem::take(&mut r.root);
                r.start = self.ft3_leaf(d, root.as_slice(), k, false).await?;
                if lookup {
                    r.leaf_end = r.start;
                } else if matches!(want, Want::Prefix(_)) {
                    r.leaf_end = self.ft3_leaf(d, root.as_slice(), k, true).await?;
                }
            }
            let mut s = ck(r.seg(n - i))?;
            s.lookup = lookup;
            m.segs.push(s);
        }
        // `sqlite3Fts3SegReaderStart`.
        for s in m.segs.as_mut_slice() {
            self.ft3_next(d, s).await?;
            if let Some(k) = key {
                while !s.eof && s.term.as_slice() < k {
                    self.ft3_next(d, s).await?;
                }
                if lookup && s.term.as_slice() != k {
                    s.eof = true;
                }
            }
        }
        Ok(m)
    }

    /// The next term ([`Multi::term`]) and its doclist
    /// (`sqlite3Fts3SegReaderStep`).
    async fn ft3_step(
        &mut self,
        d: Dir,
        m: &mut Multi,
        desc: bool,
        drop_empty: bool,
    ) -> Result<Option<AVec<u8>>, S::Error> {
        loop {
            for i in core::mem::take(&mut m.cur).iter() {
                let s = &mut m.segs[*i];
                if s.lookup {
                    s.eof = true;
                } else {
                    self.ft3_next(d, s).await?;
                }
            }
            for (i, s) in m.segs.iter().enumerate().filter(|(_, s)| !s.eof) {
                let c = m
                    .cur
                    .as_slice()
                    .first()
                    .map_or(core::cmp::Ordering::Less, |b| {
                        s.term.as_slice().cmp(m.segs[*b].term.as_slice())
                    });
                if c.is_lt() {
                    m.cur.clear();
                }
                if c.is_le() {
                    m.cur.push(i);
                }
            }
            let Some(first) = m.cur.as_slice().first() else {
                return Ok(None);
            };
            m.term = m.segs[*first].term.clone();
            m.started = true;
            // (Pending rows run up, whatever the table's order.)
            let turned = match &m.segs[*first] {
                s if desc && s.is_pending() => Some(ck(seg::reverse(s.doclist()))?),
                _ => None,
            };
            let mut lists: AVec<&[u8]> = AVec::new();
            for i in m.cur.iter() {
                lists.push(match &turned {
                    Some(r) if m.segs[*i].is_pending() => r.as_slice(),
                    _ => m.segs[*i].doclist(),
                });
            }
            let dl = match lists.as_slice() {
                [one] if !drop_empty => copy_vec(one),
                l => ck(seg::merge(l, desc, drop_empty))?,
            };
            if !dl.is_empty() {
                return Ok(Some(dl));
            }
        }
    }

    // -----------------------------------------------------------
    // Merges
    // -----------------------------------------------------------

    /// Every term of `m` into a new segment at (`level`, `idx`), the
    /// segments `old` it replaces deleted (`fts3SegmentMerge`'s end).
    #[allow(clippy::too_many_arguments)]
    async fn ft3_merge(
        &mut self,
        t: &Tab3,
        st: &mut Ft3,
        mut m: Multi,
        old: AVec<SegRow>,
        level: i64,
        idx: i64,
        drop_empty: bool,
        promote: bool,
    ) -> Result<(), S::Error> {
        let d = t.dir;
        let desc = t.cfg.desc;
        let mut w: Option<SegWriter> = None;
        while let Some(dl) = self.ft3_step(d, &mut m, desc, drop_empty).await? {
            if w.is_none() {
                w = Some(SegWriter::new(d.node, self.ft3_next_block(d).await?));
            }
            if let Some(w) = &mut w
                && let Some((n, b)) = ck(w.add(m.term.as_slice(), dl.as_slice()))?
            {
                self.ft3_blocks(d, &[(n, b)]).await?;
                st.leaves += 1;
            }
        }
        for s in m.segs.iter().filter(|s| !s.is_pending() && s.start != 0) {
            self.ft3_free(d, s.start, s.end).await?;
        }
        for r in old.iter() {
            self.ft3_row_del(d, r).await?;
        }
        if !old.is_empty() {
            self.env.changes.set(old.len() as i64);
        }
        let Some(w) = w else {
            return Ok(());
        };
        let (blocks, b) = w.finish();
        self.ft3_blocks(d, blocks.as_slice()).await?;
        let size = b.size;
        self.ft3_row_new(
            d,
            SegRow {
                rowid: 0,
                level,
                idx,
                start: b.start,
                leaf_end: b.leaf_end,
                end: end_value(b.end, size),
                root: b.root,
            },
        )
        .await?;
        st.leaves += 1;
        if promote {
            self.ft3_promote(d, level, size).await?;
        }
        Ok(())
    }

    /// `fts3PromoteSegments`: when every segment above `level` is no
    /// larger than one of `size` bytes just made there, they join it.
    async fn ft3_promote(&mut self, d: Dir, level: i64, size: i64) -> Result<(), S::Error> {
        let last = (level / seg::MAX_LEVEL + 1) * seg::MAX_LEVEL - 1;
        let mut rows = self.ft3_rows(d, level, last).await?;
        let limit = size.wrapping_mul(3) / 2;
        let mut above = false;
        for r in rows.iter().filter(|r| r.level > level) {
            let n = r.extent().1;
            if n <= 0 || n > limit {
                return Ok(());
            }
            above = true;
        }
        if !above {
            return Ok(());
        }
        crate::arena::sort_by(rows.as_mut_slice(), &mut |a, b| {
            b.level.cmp(&a.level).then(a.idx.cmp(&b.idx))
        });
        for r in rows.iter() {
            self.ft3_key(d, r, false).await?;
        }
        let n = rows.len() as i64;
        for (i, mut r) in rows.into_iter().enumerate() {
            r.level = level;
            r.idx = i as i64;
            self.ft3_key(d, &r, true).await?;
            self.ft3_row_put(d, &r).await?;
        }
        // (The pin numbers the rows at level -1, then moves them all.)
        self.env.nested(n);
        Ok(())
    }

    /// `SQL_NEXT_SEGMENT_INDEX`.
    async fn ft3_next_idx(&mut self, d: Dir, level: i64) -> Result<i64, S::Error> {
        let rows = self.ft3_rows(d, level, level).await?;
        Ok(rows.as_slice().last().map_or(0, |r| r.idx + 1))
    }

    /// The pending terms into level-0 segments
    /// (`sqlite3Fts3PendingTermsFlush`), full levels merged first.
    async fn ft3_flush(&mut self, t: &Tab3, st: &mut Ft3) -> Result<(), S::Error> {
        let d = t.dir;
        for i in 0..st.pend.len() {
            if st.pend[i].is_empty() {
                continue;
            }
            let base = seg::abs_level(st.langid, t.cfg.nindex(), i, 0);
            // `fts3AllocateSegdirIdx`: a level with 16 segments merges
            // into the next, which may be full too.
            let mut full = 0;
            let mut idx = self.ft3_next_idx(d, base).await?;
            let mut n = idx;
            while n >= seg::MERGE_COUNT {
                full += 1;
                n = self.ft3_next_idx(d, base + full).await?;
            }
            if full > 0 {
                let top = base + seg::MAX_LEVEL - 1;
                let max = self.ft3_max_level(d, base, top).await?;
                for lv in (base..base + full).rev() {
                    let to = self.ft3_next_idx(d, lv + 1).await?;
                    let old = self.ft3_rows(d, lv, lv).await?;
                    let m = self.ft3_open(d, lv, lv, None, Want::All).await?;
                    self.ft3_merge(t, st, m, old, lv + 1, to, lv + 1 > max, lv + 1 < max)
                        .await?;
                }
                idx = 0;
            }
            let p = core::mem::take(&mut st.pend[i]);
            let m = self.ft3_open(d, 1, 0, Some(&p), Want::All).await?;
            drop(p);
            self.ft3_merge(t, st, m, AVec::new(), base, idx, false, true)
                .await?;
        }
        if t.stat.is_some() && st.leaves > 0 && self.ft3_auto(t) == AUTO_UNREAD {
            let v = match self.ft3_stat(t, STAT_AUTOMERGE).await? {
                Some(v) => match int64_value(&v) {
                    1 => 8,
                    v => v,
                },
                None => 0,
            };
            self.ft3_auto_set(t, v);
        }
        st.clear();
        Ok(())
    }

    /// The largest level of `lo ..= hi` (0: none).
    async fn ft3_max_level(&mut self, d: Dir, lo: i64, hi: i64) -> Result<i64, S::Error> {
        let rows = self.ft3_rows(d, lo, hi).await?;
        Ok(rows.as_slice().last().map_or(0, |r| r.level))
    }

    /// `Fts3Table::nAutoincrmerge`, which the connection keeps.
    fn ft3_auto(&self, t: &Tab3) -> i64 {
        self.ft3_auto
            .iter()
            .find(|a| eq_ci(a.0.as_slice(), t.name.as_slice()))
            .map_or(AUTO_UNREAD, |a| a.1)
    }

    fn ft3_auto_set(&mut self, t: &Tab3, v: i64) {
        self.ft3_auto_forget(t.name.as_slice());
        self.ft3_auto.push((t.name.clone(), v));
    }

    pub(super) fn ft3_auto_forget(&mut self, name: &[u8]) {
        if let Some(i) = self
            .ft3_auto
            .iter()
            .position(|a| eq_ci(a.0.as_slice(), name))
        {
            self.ft3_auto.remove_at(i);
        }
    }

    /// Table `name`'s pending terms written; at a commit (`end`),
    /// `automerge`'s work too (`fts3SyncMethod`).
    pub(super) fn ft3_sync<'x>(
        &'x mut self,
        name: &'x [u8],
        st: &'x mut Ft3,
        end: bool,
    ) -> Fut<'x, Result<(), S::Error>> {
        Box::pin(async move {
            let Some(t) = self.ft3_resolve(name).await? else {
                return Ok(());
            };
            // (`fts3SyncMethod` keeps the caller's last_insert_rowid().)
            let last = self.env.last_rowid.get();
            self.ft3_flush(&t, st).await?;
            let auto = self.ft3_auto(&t);
            if end && st.leaves > 4 && auto != 0 && auto != AUTO_UNREAD {
                let rows = self.ft3_rows(t.dir, i64::MIN, i64::MAX).await?;
                let mx = rows.iter().map(|r| r.level % seg::MAX_LEVEL).max();
                let mut a = st.leaves * mx.unwrap_or(0);
                a += a / 2;
                if a > 64 {
                    self.ft3_incrmerge(&t, a, auto).await?;
                }
            }
            self.env.last_rowid.set(last);
            Ok(())
        })
    }

    /// Table `name`'s pending terms written, the table staying in the
    /// transaction (`fts3RenameMethod`).
    pub(super) async fn ft3_sync_one(&mut self, name: &[u8]) -> Result<(), S::Error> {
        if self.ft_pending(name).is_none() {
            return Ok(());
        }
        let mut st = self.ft_take(name, crate::fts5::Detail::Full, 0);
        let r = match st.three.as_deref_mut() {
            Some(s) => self.ft3_sync(name, s, false).await,
            None => Ok(()),
        };
        self.fts.push(st);
        r
    }

    /// `sqlite3Fts3Incrmerge`: up to `nmerge` leaves written, taking
    /// levels of at least `nmin` segments.
    async fn ft3_incrmerge(&mut self, t: &Tab3, nmerge: i64, nmin: i64) -> Result<(), S::Error> {
        let d = t.dir;
        let desc = t.cfg.desc;
        let span = seg::MAX_LEVEL * t.cfg.nindex() as i64;
        let mut hint = blob(self.ft3_stat(t, STAT_HINT).await?.as_ref());
        let mut dirty = false;
        let mut rem = nmerge;
        let mut level = 0;
        while rem > 0 {
            // SQL_FIND_MERGE_LEVEL: the lowest level, the fullest one,
            // with enough segments.
            let mut found: Option<(i64, i64)> = None;
            let mut run = (0, 0);
            let all = self.ft3_rows(d, i64::MIN, i64::MAX).await?;
            for (i, r) in all.iter().enumerate() {
                run = if i > 0 && run.0 == r.level {
                    (r.level, run.1 + 1)
                } else {
                    (r.level, 1)
                };
                if all
                    .as_slice()
                    .get(i + 1)
                    .is_some_and(|x| x.level == r.level)
                    || run.1 < nmin.max(2)
                {
                    continue;
                }
                let k = |x: (i64, i64)| (x.0 % seg::MAX_LEVEL, -x.1);
                if found.is_none_or(|f| k(run) < k(f)) {
                    found = Some(run);
                }
            }
            let mut nseg = -1;
            if let Some(f) = found {
                (level, nseg) = f;
            }
            let mut hinted = false;
            if !hint.is_empty() {
                let keep = hint.clone();
                let (hl, hn) = ck(seg::hint_pop(&mut hint))?;
                if nseg < 0 || level % span >= hl % span {
                    level = hl;
                    nseg = nmin.max(nseg).min(hn);
                    hinted = true;
                    dirty = true;
                } else {
                    hint = keep;
                }
            }
            if nseg <= 0 {
                break;
            }
            if level < 0 || level > span << 32 {
                return Err(corrupt());
            }
            let idx = self.ft3_next_idx(d, level + 1).await?;
            // `fts3SegmentIsMaxLevel`.
            let drop_empty = (idx == 0 || (hinted && idx == 1)) && {
                let top = ((level + 1) / seg::MAX_LEVEL + 1) * seg::MAX_LEVEL;
                self.ft3_rows(d, level + 2, top).await?.is_empty()
            };
            // `fts3IncrmergeCsr`: the oldest segments of the level.
            let rows = self.ft3_rows(d, level, level).await?;
            if (rows.len() as i64) < nseg {
                continue;
            }
            let mut m = Multi::default();
            let n = nseg as usize;
            for (i, r) in rows.iter().take(n).enumerate().rev() {
                let mut s = ck(r.seg(i))?;
                self.ft3_next(d, &mut s).await?;
                m.segs.push(s);
            }
            let mut dl = self.ft3_step(d, &mut m, desc, drop_empty).await?;
            let mut w = if hinted && idx > 0 {
                self.ft3_incr_load(d, level + 1, idx - 1, m.term.as_slice())
                    .await?
            } else {
                // `fts3IncrmergeWriter`.
                let est: i64 = rows
                    .iter()
                    .take(n)
                    .map(|r| 2 * (1 + r.leaf_end - r.start))
                    .sum();
                let start = self.ft3_next_block(d).await?;
                let end = start - 1 + est * 16;
                self.ft3_put(d.segments, end, &[Value::Null, Value::Null])
                    .await?;
                IncrWriter::new(d.node, idx, start, end, est)
            };
            let mut left = nseg;
            if w.leaf_est != 0 {
                while let Some(l) = &dl {
                    ck(w.add(m.term.as_slice(), l.as_slice()))?;
                    let out = core::mem::take(&mut w.out);
                    self.ft3_blocks(d, out.as_slice()).await?;
                    dl = self.ft3_step(d, &mut m, desc, drop_empty).await?;
                    if w.work >= rem {
                        break;
                    }
                }
                rem -= 1 + w.work;
                left = self.ft3_chomp(d, level, &m).await?;
                if left != 0 {
                    dirty = true;
                    crate::fts3::doclist::put_varint(&mut hint, level);
                    crate::fts3::doclist::put_varint(&mut hint, left);
                }
            }
            // `fts3IncrmergeRelease`.
            let size = if w.no_size { 0 } else { w.size };
            if let Some((root, leaf)) = w.finish() {
                self.ft3_blocks(d, w.out.as_slice()).await?;
                self.ft3_row_new(
                    d,
                    SegRow {
                        rowid: 0,
                        level: level + 1,
                        idx: w.idx,
                        start: w.start,
                        leaf_end: leaf,
                        end: end_value(w.end, if left == 0 { size } else { -size }),
                        root,
                    },
                )
                .await?;
            }
            if left == 0 && !w.no_size {
                self.ft3_promote(d, level + 1, size).await?;
            }
        }
        if dirty {
            self.ft3_stat_put(t, STAT_HINT, Value::Blob(hint.as_slice()))
                .await?;
        }
        Ok(())
    }

    /// `fts3IncrmergeLoad`: the segment an earlier step left at
    /// (`level`, `idx`), to go on with when it can take terms from
    /// `key` on (else a writer with no leaves to its name).
    async fn ft3_incr_load(
        &mut self,
        d: Dir,
        level: i64,
        idx: i64,
        key: &[u8],
    ) -> Result<IncrWriter, S::Error> {
        let none = IncrWriter::default();
        let rows = self.ft3_rows(d, level, level).await?;
        let Some(r) = rows.iter().find(|r| r.idx == idx) else {
            return Ok(none);
        };
        let (end, size) = r.extent();
        let size = size.wrapping_abs();
        if r.root.is_empty() {
            return Err(corrupt());
        }
        // `fts3IsAppendable`: the run's last block is there, NULL.
        let open = match btree::seek_rowid(&mut self.pager, d.segments, end).await? {
            Some(p) => matches!(field::<S::Error>(p.as_slice(), 1)?, OwnedValue::Null),
            None => false,
        };
        if !open {
            return Ok(none);
        }
        let leaf = self.ft3_block(d, r.leaf_end).await?;
        let (last, _) = ck(seg::NodeReader::new(leaf.as_slice()).and_then(seg::NodeReader::last))?;
        if key <= last.as_slice() {
            return Ok(none);
        }
        let mut h = usize::from(r.root[0]);
        if !(1..16).contains(&h) {
            return Err(corrupt());
        }
        let est = (end - r.start + 1) / 16;
        let mut w = IncrWriter::new(d.node, idx, r.start, end, est);
        w.size = size;
        w.no_size = size == 0;
        let mut child = ck(w.load(h, None, r.root.clone()))?;
        while h > 0 {
            h -= 1;
            let b = self.ft3_block(d, child).await?;
            child = ck(w.load(h, Some(child), b))?;
        }
        Ok(w)
    }

    /// `fts3IncrmergeChomp`: what was merged leaves the segments of
    /// `m`. Returns how many still hold terms.
    async fn ft3_chomp(&mut self, d: Dir, level: i64, m: &Multi) -> Result<i64, S::Error> {
        let mut left = 0;
        for s in m.segs.iter() {
            let rows = self.ft3_rows(d, level, level).await?;
            let row = rows.iter().find(|r| r.idx == s.age as i64).cloned();
            if s.eof {
                if s.start != 0 {
                    self.ft3_free(d, s.start, s.end).await?;
                }
                if let Some(r) = row {
                    self.ft3_row_del(d, &r).await?;
                }
                continue;
            }
            left += 1;
            // `fts3TruncateSegment`.
            let Some(mut r) = row else {
                continue;
            };
            let old = r.start;
            let key = s.term.as_slice();
            let (root, mut child) = ck(seg::truncate(r.root.as_slice(), key))?;
            r.root = root;
            r.start = 0;
            while child != 0 {
                r.start = child;
                let b = self.ft3_block(d, child).await?;
                let (b, c) = ck(seg::truncate(b.as_slice(), key))?;
                self.ft3_blocks(d, &[(child, b)]).await?;
                child = c;
            }
            if r.start != 0 {
                self.ft3_free(d, old, r.start - 1).await?;
            }
            self.ft3_row_put(d, &r).await?;
        }
        if left != m.segs.len() as i64 {
            // `fts3RepackSegdirLevel`.
            let rows = self.ft3_rows(d, level, level).await?;
            for (i, mut r) in rows.into_iter().enumerate() {
                if r.idx != i as i64 {
                    self.ft3_key(d, &r, false).await?;
                    r.idx = i as i64;
                    self.ft3_key(d, &r, true).await?;
                    self.ft3_row_put(d, &r).await?;
                }
            }
        }
        Ok(left)
    }

    /// The language ids of the index (`SQL_SELECT_ALL_LANGID`), and
    /// `with`.
    async fn ft3_langs(&mut self, t: &Tab3, with: i32) -> Result<AVec<i32>, S::Error> {
        let span = seg::MAX_LEVEL * t.cfg.nindex() as i64;
        let mut v: AVec<i64> = AVec::new();
        v.push(i64::from(with));
        for r in self.ft3_rows(t.dir, i64::MIN, i64::MAX).await?.iter() {
            v.push(r.level / span);
        }
        crate::arena::sort_by(v.as_mut_slice(), &mut |a, b| a.cmp(b));
        let mut out: AVec<i32> = AVec::new();
        for l in v.iter() {
            if out.as_slice().last() != Some(&(*l as i32)) {
                out.push(*l as i32);
            }
        }
        Ok(out)
    }

    /// `fts3DoOptimize`: each language's indexes into one segment
    /// each. Whether any was one already.
    async fn ft3_optimize(&mut self, t: &Tab3, st: &mut Ft3) -> Result<bool, S::Error> {
        self.ft3_flush(t, st).await?;
        let mut done = false;
        for l in self.ft3_langs(t, st.langid).await?.iter() {
            for i in 0..t.cfg.nindex() {
                let lo = seg::abs_level(*l, t.cfg.nindex(), i, 0);
                let hi = lo + seg::MAX_LEVEL - 1;
                let old = self.ft3_rows(t.dir, lo, hi).await?;
                if old.len() <= 1 {
                    done |= old.len() == 1;
                    continue;
                }
                let max = self.ft3_max_level(t.dir, lo, hi).await?;
                let m = self.ft3_open(t.dir, lo, hi, None, Want::All).await?;
                self.ft3_merge(t, st, m, old, max, 0, true, false).await?;
            }
        }
        Ok(done)
    }

    /// `optimize(t)` in a query (`sqlite3Fts3Optimize`). Whether it
    /// did anything.
    async fn ft3_optimize_now(&mut self, t: &Tab3) -> Result<bool, S::Error> {
        let sp = self.pager.sp_depth();
        let mut st = self.ft3_take(t, sp);
        let r = match st.three.as_deref_mut() {
            Some(s) => self.ft3_optimize(t, s).await,
            None => Ok(true),
        };
        if self.explicit_txn {
            self.fts.push(st);
        } else if r.is_ok() {
            self.pager.drive_commit().await?;
        }
        r.map(|done| !done)
    }

    // -----------------------------------------------------------
    // Pending terms
    // -----------------------------------------------------------

    /// `fts3PendingTermsDocid`.
    async fn ft3_docid(
        &mut self,
        t: &Tab3,
        st: &mut Ft3,
        del: bool,
        langid: i32,
        docid: i64,
    ) -> Result<(), S::Error> {
        if docid < st.docid
            || (docid == st.docid && !st.del)
            || st.langid != langid
            || st.bytes > MAX_PENDING
        {
            self.ft3_flush(t, st).await?;
        }
        st.docid = docid;
        st.langid = langid;
        st.del = del;
        Ok(())
    }

    /// The doclist rows of token `tk` of a query
    /// (`fts3TermSegReaderCursor`, `fts3TermSelect`), and the overflow
    /// pages of the leaves read (`sqlite3Fts3MsrOvfl`).
    async fn ft3_token(
        &mut self,
        t: &Tab3,
        langid: i32,
        tk: &Token,
    ) -> Result<(Rows, i64), S::Error> {
        let key = tk.text.as_slice();
        let mut parts: AVec<(usize, Want<'_>)> = AVec::new();
        if tk.prefix {
            let at = |n: usize| {
                t.cfg
                    .prefix
                    .iter()
                    .position(|p| *p as usize == n)
                    .map(|i| i + 1)
            };
            if let Some(i) = at(key.len()) {
                parts.push((i, Want::Term(key)));
            } else {
                if let Some(i) = at(key.len() + 1) {
                    parts.push((i, Want::Prefix(key)));
                    parts.push((0, Want::Term(key)));
                }
                if parts.is_empty() {
                    parts.push((0, Want::Prefix(key)));
                }
            }
        } else {
            parts.push((0, Want::Term(key)));
        }
        let desc = t.cfg.desc;
        let pgsz = i64::from(self.pager.page_size());
        let mut ovfl = 0;
        // Doclists merge pairwise by size, as a carry does.
        let mut slots: AVec<Option<Rows>> = AVec::new();
        for (i, want) in parts.iter() {
            let pend = self
                .ft_pending(t.name.as_slice())
                .and_then(|s| s.three.as_deref())
                .filter(|s| s.langid == langid)
                .and_then(|s| s.pend.as_slice().get(*i))
                .cloned();
            let lo = seg::abs_level(langid, t.cfg.nindex(), *i, 0);
            let hi = lo + seg::MAX_LEVEL - 1;
            let mut m = self.ft3_open(t.dir, lo, hi, pend.as_ref(), *want).await?;
            if t.cfg.fts4 {
                for s in m.segs.iter().filter(|s| !s.is_pending() && s.start != 0) {
                    for n in s.start..=s.leaf_end {
                        let len = self.ft3_block(t.dir, n).await?.len() as i64;
                        if len + 35 > pgsz {
                            ovfl += (len + 34) / pgsz;
                        }
                    }
                }
            }
            while let Some(dl) = self.ft3_step(t.dir, &mut m, desc, true).await? {
                if !m.term.as_slice().starts_with(key) {
                    break;
                }
                let mut r = ck(Rows::read(dl.as_slice(), desc))?;
                let mut k = 0;
                loop {
                    if k == slots.len() {
                        slots.push(None);
                    }
                    match slots[k].take() {
                        Some(o) => r = ck(o.or(&r, desc))?,
                        None => break,
                    }
                    k += 1;
                }
                slots[k] = Some(r);
            }
        }
        let mut out = Rows::default();
        for r in slots.into_iter().flatten() {
            out = ck(r.or(&out, desc))?;
        }
        Ok((out, ovfl))
    }

    // -----------------------------------------------------------
    // Integrity
    // -----------------------------------------------------------

    /// The checksum of the index (`fts3ChecksumIndex`, every language
    /// and index).
    async fn ft3_checksum(&mut self, t: &Tab3, st: Option<&Ft3>) -> Result<u64, S::Error> {
        let with = st.as_ref().map_or(0, |s| s.langid);
        let mut sum = 0;
        for l in self.ft3_langs(t, with).await?.iter() {
            for i in 0..t.cfg.nindex() {
                let lo = seg::abs_level(*l, t.cfg.nindex(), i, 0);
                let pend = st
                    .as_ref()
                    .filter(|s| s.langid == *l)
                    .and_then(|s| s.pend.as_slice().get(i));
                let mut m = self
                    .ft3_open(t.dir, lo, lo + seg::MAX_LEVEL - 1, pend, Want::All)
                    .await?;
                while let Some(dl) = self.ft3_step(t.dir, &mut m, t.cfg.desc, true).await? {
                    sum ^= ck(seg::checksum_doclist(
                        m.term.as_slice(),
                        dl.as_slice(),
                        *l,
                        i,
                        t.cfg.desc,
                    ))?;
                }
            }
        }
        Ok(sum)
    }
}

/// A content row: its docid, column values and language id.
type Content = (i64, AVec<OwnedValue>, OwnedValue);

impl<S: Storage> Statement<'_, S> {
    // -----------------------------------------------------------
    // CREATE
    // -----------------------------------------------------------

    /// `fts3CreateTables`.
    pub(super) fn ft3_create<'x>(
        &'x mut self,
        name: &'x [u8],
        cfg: &'x Config,
    ) -> Fut<'x, Result<(), S::Error>> {
        Box::pin(async move {
            if cfg.content.is_none() {
                let mut cols = copy_vec(b"docid INTEGER PRIMARY KEY");
                for (i, c) in cfg.cols.iter().enumerate() {
                    cols.extend_from_slice(b", ");
                    let mut n = copy_vec(b"c");
                    crate::record::render_int(i as i64, &mut n);
                    n.extend_from_slice(c.as_slice());
                    quote_sq(n.as_slice(), &mut cols);
                }
                if cfg.langid.is_some() {
                    cols.extend_from_slice(b", langid");
                }
                self.ft_shadow(name, b"_content", cols.as_slice(), false)
                    .await?;
            }
            self.ft_shadow(
                name,
                b"_segments",
                b"blockid INTEGER PRIMARY KEY, block BLOB",
                false,
            )
            .await?;
            self.ft_shadow(
                name,
                b"_segdir",
                b"level INTEGER,idx INTEGER,start_block INTEGER,leaves_end_block INTEGER,\
              end_block INTEGER,root BLOB,PRIMARY KEY(level, idx)",
                false,
            )
            .await?;
            let mut tname = copy_vec(name);
            tname.extend_from_slice(b"_segdir");
            let mut iname = copy_vec(b"sqlite_autoindex_");
            iname.extend_from_slice(tname.as_slice());
            iname.extend_from_slice(b"_1");
            let root = alloc_root!(&mut self.conn.pager);
            btree::create_empty_index_root(&mut self.conn.pager, root).await?;
            self.insert_schema_row(b"index", iname.as_slice(), tname.as_slice(), root, None)
                .await?;
            if cfg.docsize {
                self.ft_shadow(
                    name,
                    b"_docsize",
                    b"docid INTEGER PRIMARY KEY, size BLOB",
                    false,
                )
                .await?;
            }
            if cfg.fts4 {
                self.ft3_create_stat(name).await?;
            }
            Ok(())
        })
    }

    async fn ft3_create_stat(&mut self, name: &[u8]) -> Result<u32, S::Error> {
        self.ft_shadow(name, b"_stat", b"id INTEGER PRIMARY KEY, value BLOB", false)
            .await
    }

    // -----------------------------------------------------------
    // Content
    // -----------------------------------------------------------

    /// The content rows (`zReadExprlist`): row `id`'s, or every one.
    async fn ft3_content(&mut self, t: &Tab3, id: Option<i64>) -> Result<AVec<Content>, S::Error> {
        let n = t.cfg.cols.len();
        let mut out = AVec::new();
        if let (Some(root), None) = (t.content, &t.cfg.uncompress) {
            let read = |k: i64, p: &[u8]| -> Result<Content, S::Error> {
                let v = crate::record::decode_record::<S::Error>(p, n + 2)?;
                let at = |i: usize| {
                    v.as_slice()
                        .get(i)
                        .map_or(OwnedValue::Null, |v| OwnedValue::from_value(*v))
                };
                Ok((k, (1..=n).map(at).collect(), at(n + 1)))
            };
            if let Some(k) = id {
                if let Some(p) = btree::seek_rowid(&mut self.conn.pager, root, k).await? {
                    out.push(read(k, p.as_slice())?);
                }
                return Ok(out);
            }
            let mut cur = ScanCursor::new(root);
            let mut buf = AVec::new();
            while let Some(k) = cur.next_row_into(&mut self.conn.pager, &mut buf).await? {
                out.push(read(k, buf.as_slice())?);
            }
            return Ok(out);
        }
        let mut q = copy_vec(b"SELECT rowid");
        for (i, c) in t.cfg.cols.iter().enumerate() {
            q.push(b',');
            let mut col = AVec::new();
            if t.content.is_some() {
                if let Some(f) = &t.cfg.uncompress {
                    func_name(f.as_slice(), &mut q);
                }
                col.push(b'c');
                crate::record::render_int(i as i64, &mut col);
            }
            col.extend_from_slice(c.as_slice());
            q.extend_from_slice(b"(x.");
            quote_dq(col.as_slice(), &mut q);
            q.push(b')');
        }
        if let Some(l) = &t.cfg.langid {
            q.extend_from_slice(b",x.");
            let own = t.content.is_some();
            quote_dq(if own { b"langid" } else { l.as_slice() }, &mut q);
        }
        q.extend_from_slice(b" FROM ");
        let mut from = t.name.clone();
        from.extend_from_slice(b"_content");
        quote_dq(t.cfg.content.as_ref().unwrap_or(&from).as_slice(), &mut q);
        q.extend_from_slice(b" AS x");
        if let Some(k) = id {
            q.extend_from_slice(b" WHERE rowid=");
            crate::record::render_int(k, &mut q);
        }
        let rows = self.ft_sql(q.as_slice()).await.map_err(|e| match e {
            Error::Schema { .. } => logic(),
            e => e,
        })?;
        for r in rows.iter() {
            out.push((
                int(r.as_slice().first()),
                r.iter().skip(1).take(n).cloned().collect(),
                r.as_slice().get(n + 1).cloned().unwrap_or(OwnedValue::Null),
            ));
        }
        Ok(out)
    }

    /// `vals` through the `compress=` function.
    async fn ft3_compress(
        &mut self,
        t: &Tab3,
        vals: &[OwnedValue],
    ) -> Result<AVec<OwnedValue>, S::Error> {
        let Some(f) = &t.cfg.compress else {
            return Ok(vals.iter().cloned().collect());
        };
        let mut q = copy_vec(b"SELECT ");
        for (i, v) in vals.iter().enumerate() {
            if i > 0 {
                q.push(b',');
            }
            func_name(f.as_slice(), &mut q);
            q.push(b'(');
            // (A text can hold a NUL, which ends a literal.)
            let text = matches!(v, OwnedValue::Text(_));
            let v = match v {
                OwnedValue::Text(b) => OwnedValue::Blob(b.clone()),
                v => v.clone(),
            };
            if text {
                q.extend_from_slice(b"CAST(");
            }
            q.extend_from_slice(blob(Some(&crate::func::quote::<S::Error>(&v)?)).as_slice());
            if text {
                q.extend_from_slice(b" AS TEXT)");
            }
            q.push(b')');
        }
        let rows = self.ft_sql(q.as_slice()).await.map_err(|e| match e {
            Error::Schema { .. } => logic(),
            e => e,
        })?;
        rows.into_iter().next().ok_or(logic())
    }

    // -----------------------------------------------------------
    // Rows
    // -----------------------------------------------------------

    /// The tokens of `vals` into the pending terms, as row
    /// `st.docid`'s (or its deletion), and their counts into `sz`:
    /// per column its tokens, then all bytes (`fts3InsertTerms`).
    fn ft3_terms(t: &Tab3, st: &mut Ft3, vals: &[OwnedValue], del: bool, sz: &mut [u32]) {
        let n = t.cfg.cols.len();
        for (i, v) in vals.iter().take(n).enumerate() {
            if t.cfg.notindexed.as_slice().get(i) == Some(&true) {
                continue;
            }
            let Some(z) = text_of(v) else {
                sz[i] = 0;
                continue;
            };
            let mut pos = 0;
            let col = if del { -1 } else { i as i64 };
            t.cfg
                .tok
                .tokenize(cstr(z.as_slice()), &mut |tok: &[u8], _, _| {
                    let docid = st.docid;
                    for (k, p) in st.pend.as_mut_slice().iter_mut().enumerate() {
                        let len = match k {
                            0 => tok.len(),
                            k => t.cfg.prefix[k - 1] as usize,
                        };
                        if let Some(key) = tok.get(..len) {
                            st.bytes += p.add(key, docid, col, pos);
                        }
                    }
                    pos += 1;
                    true
                });
            sz[i] = sz[i].wrapping_add(pos as u32);
            sz[n] = sz[n].wrapping_add(z.len() as u32);
        }
    }

    /// `fts3DeleteByRowid`: how the row count changed; `None` when
    /// the table is empty now.
    async fn ft3_delete(
        &mut self,
        t: &Tab3,
        st: &mut Ft3,
        id: &OwnedValue,
        sz: &mut [u32],
    ) -> Result<Option<i64>, S::Error> {
        let id = match Self::ft_insert_rowid(id) {
            Ok(OwnedValue::Integer(i)) => i,
            _ => return Ok(Some(0)),
        };
        let Some((docid, vals, lang)) = self.ft3_content(t, Some(id)).await?.into_iter().next()
        else {
            return Ok(Some(0));
        };
        let lang = if t.cfg.langid.is_some() {
            int64_value(&lang) as i32
        } else {
            0
        };
        self.conn.ft3_docid(t, st, true, lang, docid).await?;
        Self::ft3_terms(t, st, vals.as_slice(), true, sz);
        if let Some(root) = t.content {
            // `fts3IsEmpty`: no other row.
            let mut cur = ScanCursor::new(root);
            let mut buf = AVec::new();
            let mut other = false;
            while let Some(k) = cur.next_row_into(&mut self.conn.pager, &mut buf).await? {
                other = k != id;
                if other {
                    break;
                }
            }
            if !other {
                self.ft3_delete_all(t, st, true).await?;
                return Ok(None);
            }
            self.conn.ft3_del(root, id).await?;
        }
        if let Some(root) = t.docsize {
            self.conn.ft3_del(root, id).await?;
        }
        Ok(Some(-1))
    }

    /// `fts3DeleteAll`.
    async fn ft3_delete_all(
        &mut self,
        t: &Tab3,
        st: &mut Ft3,
        content: bool,
    ) -> Result<(), S::Error> {
        st.clear();
        let d = t.dir;
        let c = &mut self.conn;
        if let Some(root) = t.content.filter(|_| content) {
            c.ft3_clear(root, false).await?;
        }
        c.ft3_clear(d.segments, false).await?;
        c.ft3_clear(d.segdir, false).await?;
        c.ft3_clear(d.key, true).await?;
        for root in [t.docsize, t.stat].into_iter().flatten() {
            c.ft3_clear(root, false).await?;
        }
        Ok(())
    }

    /// `fts3InsertData`: the new row's docid. `vals`: the columns,
    /// the table column, docid and language id.
    async fn ft3_insert(
        &mut self,
        t: &Tab3,
        rid: &OwnedValue,
        vals: &[OwnedValue],
        new: bool,
    ) -> Result<i64, S::Error> {
        let n = t.cfg.cols.len();
        let null = OwnedValue::Null;
        let docid = vals.get(n + 1).unwrap_or(&null);
        let given = !matches!(docid, OwnedValue::Null);
        let id = if given { docid } else { rid };
        let Some(root) = t.content else {
            return match id {
                OwnedValue::Integer(i) => Ok(*i),
                _ => Err(constraint()),
            };
        };
        let cols = self.ft3_compress(t, &vals[..n.min(vals.len())]).await?;
        if given && new && !matches!(rid, OwnedValue::Null) {
            return Err(logic());
        }
        let id = match Self::ft_insert_rowid(id)? {
            OwnedValue::Integer(i) => i,
            _ => btree::new_rowid(&mut self.conn.pager, root).await?,
        };
        if btree::seek_rowid(&mut self.conn.pager, root, id)
            .await?
            .is_some()
        {
            return Err(constraint());
        }
        let mut v = AVec::new();
        v.push(Value::Null);
        for x in cols.iter() {
            v.push(x.as_value());
        }
        if t.cfg.langid.is_some() {
            v.push(Value::Integer(i64::from(int(vals.get(n + 2)) as i32)));
        }
        self.conn.ft3_put(root, id, v.as_slice()).await?;
        Ok(id)
    }

    /// `fts3UpdateDocTotals`.
    async fn ft3_totals(
        &mut self,
        t: &Tab3,
        ins: &[u32],
        del: &[u32],
        chng: i64,
    ) -> Result<(), S::Error> {
        let n = t.cfg.cols.len() + 2;
        let old = blob(self.conn.ft3_stat(t, STAT_TOTALS).await?.as_ref());
        let mut a = seg::decode_ints(old.as_slice(), n);
        a[0] = if chng < 0 && i64::from(a[0]) < -chng {
            0
        } else {
            a[0].wrapping_add(chng as u32)
        };
        for (x, (i, d)) in a.as_mut_slice()[1..].iter_mut().zip(ins.iter().zip(del)) {
            let up = x.wrapping_add(*i);
            *x = up.saturating_sub(*d);
        }
        let b = seg::encode_ints(a.as_slice());
        self.conn
            .ft3_stat_put(t, STAT_TOTALS, Value::Blob(b.as_slice()))
            .await
    }

    async fn ft3_docsize(&mut self, t: &Tab3, id: i64, sz: &[u32]) -> Result<(), S::Error> {
        if let Some(root) = t.docsize {
            let b = seg::encode_ints(&sz[..sz.len() - 1]);
            self.conn
                .ft3_put(root, id, &[Value::Null, Value::Blob(b.as_slice())])
                .await?;
        }
        Ok(())
    }

    /// `sqlite3Fts3UpdateMethod` for one row: the new row's docid.
    async fn ft3_update(
        &mut self,
        t: &Tab3,
        st: &mut Ft3,
        old: Option<i64>,
        new: Option<(&OwnedValue, &[OwnedValue])>,
        replace: bool,
    ) -> Result<Option<i64>, S::Error> {
        let n = t.cfg.cols.len();
        let mut del: AVec<u32> = AVec::filled(0, n + 1);
        let mut ins = del.clone();
        let mut chng = 0;
        let mut done = None;
        if new.is_some_and(|(_, v)| (int(v.get(n + 2)) as i32) < 0) {
            return Err(constraint());
        }
        // The rows to delete: one a REPLACE meets, and the old one.
        let mut gone: AVec<OwnedValue> = AVec::new();
        if let Some((rid, vals)) = new
            && t.content.is_some()
        {
            let id = match vals.get(n + 1) {
                None | Some(OwnedValue::Null) => rid,
                Some(d) => d,
            };
            if !matches!(id, OwnedValue::Null) && old.is_none_or(|o| o != int64_value(id)) {
                if replace {
                    gone.push(id.clone());
                } else {
                    done = Some(self.ft3_insert(t, rid, vals, old.is_none()).await?);
                }
            }
        }
        if let Some(o) = old {
            gone.push(OwnedValue::Integer(o));
        }
        for id in gone.iter() {
            match self.ft3_delete(t, st, id, del.as_mut_slice()).await? {
                Some(k) => chng += k,
                None => {
                    chng = 0;
                    del = AVec::filled(0, n + 1);
                }
            }
        }
        let mut out = None;
        if let Some((rid, vals)) = new {
            let id = match done {
                Some(id) => id,
                None => match self.ft3_insert(t, rid, vals, old.is_none()).await {
                    Err(Error::Schema {
                        kind: SchemaKind::Fts4Constraint,
                    }) if t.content.is_some() => return Err(corrupt()),
                    r => r?,
                },
            };
            let lang = int(vals.get(n + 2)) as i32;
            self.conn.ft3_docid(t, st, false, lang, id).await?;
            Self::ft3_terms(t, st, vals, false, ins.as_mut_slice());
            self.ft3_docsize(t, id, ins.as_slice()).await?;
            chng += 1;
            out = Some(id);
        }
        if t.cfg.fts4 {
            self.ft3_totals(t, ins.as_slice(), del.as_slice(), chng)
                .await?;
        }
        Ok(out)
    }

    /// `fts3SpecialInsert`: `INSERT INTO t(t) VALUES(z)`.
    async fn ft3_special(&mut self, t: &mut Tab3, st: &mut Ft3, z: &[u8]) -> Result<(), S::Error> {
        fn getint(z: &[u8]) -> (i64, &[u8]) {
            let mut v = 0;
            let mut i = 0;
            while let Some(c) = z.get(i).filter(|c| c.is_ascii_digit() && v < 214_748_363) {
                v = v * 10 + i64::from(c - b'0');
                i += 1;
            }
            (v, &z[i..])
        }
        let arg = |p: &[u8]| {
            z.get(..p.len())
                .filter(|h| z.len() > p.len() && eq_ci(h, p))
                .map(|_| &z[p.len()..])
        };
        if eq_ci(z, b"optimize") {
            self.conn.ft3_optimize(t, st).await?;
        } else if eq_ci(z, b"flush") {
            self.conn.ft3_flush(t, st).await?;
        } else if eq_ci(z, b"rebuild") {
            self.ft3_rebuild(t, st).await?;
        } else if eq_ci(z, b"integrity-check") {
            if !self.ft3_intact(t, Some(st)).await? {
                return Err(corrupt());
            }
        } else if let Some(a) = arg(b"merge=") {
            let (n, rest) = getint(a);
            let (min, rest) = match rest {
                [b',', r @ ..] if !r.is_empty() => getint(r),
                r => (seg::MERGE_COUNT / 2, r),
            };
            if !rest.is_empty() || min < 2 {
                return Err(logic());
            }
            self.ft3_need_stat(t, st).await?;
            self.conn.ft3_incrmerge(t, n, min).await?;
        } else if let Some(a) = arg(b"automerge=") {
            let mut n = getint(a).0;
            if n == 1 || n > seg::MERGE_COUNT {
                n = 8;
            }
            self.conn.ft3_auto_set(t, n);
            self.ft3_need_stat(t, st).await?;
            self.conn
                .ft3_stat_put(t, STAT_AUTOMERGE, Value::Integer(n))
                .await?;
        } else {
            return Err(logic());
        }
        Ok(())
    }

    /// An fts3 table gets its `%_stat` when a command needs it.
    async fn ft3_need_stat(&mut self, t: &mut Tab3, st: &mut Ft3) -> Result<(), S::Error> {
        if t.stat.is_none() {
            // (The nested CREATE TABLE's statement savepoint.)
            if st.dirty() {
                self.conn.ft3_flush(t, st).await?;
                self.conn.env.nested(1);
            }
            t.stat = Some(self.ft3_create_stat(t.name.clone().as_slice()).await?);
            self.conn.pager.bump_schema_cookie();
        }
        Ok(())
    }

    /// `fts3DoRebuild`.
    async fn ft3_rebuild(&mut self, t: &Tab3, st: &mut Ft3) -> Result<(), S::Error> {
        self.ft3_delete_all(t, st, false).await?;
        let n = t.cfg.cols.len();
        let mut all: AVec<u32> = AVec::filled(0, n + 1);
        let zero = all.clone();
        let rows = self.ft3_content(t, None).await?;
        let count = rows.len() as i64;
        for (id, vals, lang) in rows.into_iter() {
            let lang = if t.cfg.langid.is_some() {
                int64_value(&lang) as i32
            } else {
                0
            };
            self.conn.ft3_docid(t, st, false, lang, id).await?;
            let mut sz = zero.clone();
            Self::ft3_terms(t, st, vals.as_slice(), false, sz.as_mut_slice());
            self.ft3_docsize(t, id, sz.as_slice()).await?;
            for (a, s) in all.as_mut_slice().iter_mut().zip(sz.iter()) {
                *a = a.wrapping_add(*s);
            }
        }
        if t.cfg.fts4 {
            self.ft3_totals(t, all.as_slice(), zero.as_slice(), count)
                .await?;
        }
        Ok(())
    }

    /// `sqlite3Fts3IntegrityCheck`: whether the index holds the
    /// content's terms and no others.
    /// (`st`: its pending terms.)
    async fn ft3_intact(&mut self, t: &Tab3, st: Option<&Ft3>) -> Result<bool, S::Error> {
        let sum = match self.conn.ft3_checksum(t, st).await {
            Ok(s) => s,
            Err(Error::Schema {
                kind: SchemaKind::VtabCorrupt,
            }) => return Ok(false),
            Err(e) => return Err(e),
        };
        if t.cfg.content.as_ref().is_some_and(AVec::is_empty) {
            return Ok(true);
        }
        let mut want = 0;
        for (id, vals, lang) in self.ft3_content(t, None).await?.iter() {
            let lang = if t.cfg.langid.is_some() {
                int64_value(lang) as i32
            } else {
                0
            };
            for (c, v) in vals.iter().enumerate() {
                let Some(z) = text_of(v).filter(|_| !t.cfg.notindexed[c]) else {
                    continue;
                };
                let mut pos = 0;
                t.cfg
                    .tok
                    .tokenize(cstr(z.as_slice()), &mut |tok: &[u8], _, _| {
                        let col = c as i64;
                        want ^= seg::checksum(tok, lang, 0, *id, col, pos);
                        for (i, n) in t.cfg.prefix.iter().enumerate() {
                            if let Some(k) = tok.get(..*n as usize) {
                                want ^= seg::checksum(k, lang, i + 1, *id, col, pos);
                            }
                        }
                        pos += 1;
                        true
                    });
            }
        }
        Ok(sum == want)
    }

    /// `PRAGMA integrity_check`'s line for table `name`
    /// (`fts3IntegrityMethod`).
    pub(super) fn ft3_check<'x>(
        &'x mut self,
        name: &'x [u8],
    ) -> Fut<'x, Result<Option<AVec<u8>>, S::Error>> {
        Box::pin(async move {
            let Some(vt) = self.conn.vtab_named(name) else {
                return Ok(None);
            };
            let Some(cfg) = vt?.0.fts3 else {
                return Ok(None);
            };
            let st = self.conn.ft_pending(name).and_then(|s| s.three.clone());
            let r = match self.conn.ft3_tab(name, &cfg) {
                Ok(t) => self.ft3_intact(&t, st.as_deref()).await,
                Err(e) => Err(e),
            };
            let (head, tail): (&[u8], &[u8]) = match r {
                Ok(true) => return Ok(None),
                Ok(false) => (b"malformed", b""),
                Err(Error::Schema {
                    kind: SchemaKind::Fts5Command,
                }) => (b"unable to validate the", b": SQL logic error"),
                Err(Error::Schema {
                    kind: SchemaKind::VtabCorrupt,
                }) => (
                    b"unable to validate the",
                    b": database disk image is malformed",
                ),
                Err(e) => return Err(e),
            };
            let mut m = copy_vec(head);
            m.extend_from_slice(b" inverted index for FTS");
            m.push(if cfg.fts4 { b'4' } else { b'3' });
            m.extend_from_slice(b" table ");
            #[cfg(feature = "attach")]
            m.extend_from_slice(self.conn.schema_label());
            #[cfg(not(feature = "attach"))]
            m.extend_from_slice(b"main");
            m.push(b'.');
            m.extend_from_slice(name);
            m.extend_from_slice(tail);
            Ok(Some(m))
        })
    }

    // -----------------------------------------------------------
    // The write statement
    // -----------------------------------------------------------

    /// Run the rows `work` of an INSERT, UPDATE or DELETE (each new
    /// row's values: the columns, then the hidden ones).
    pub(super) fn ft3_exec<'x>(
        &'x mut self,
        name: &'x [u8],
        cfg: &'x Config,
        work: AVec<Work>,
        conflict: ConflictAction,
        multi: bool,
        ret: &'x [RExpr],
    ) -> Fut<'x, Result<(), S::Error>> {
        Box::pin(async move {
            let mut t = self.conn.ft3_tab(name, cfg)?;
            let explicit = self.conn.explicit_txn;
            let user_sp = self.stmt_sp.unwrap_or_else(|| self.conn.pager.sp_depth());
            let stmt_level = explicit && multi && !self.conn.fts_in_program();
            let sp = user_sp + usize::from(stmt_level);
            let mut st = self.conn.ft3_take(&t, sp);
            let snapshot = explicit.then(|| st.clone());
            if stmt_level {
                st.sp = sp;
            }
            let r = match st.three.as_deref_mut() {
                Some(s) => self.ft3_write(&mut t, s, work, conflict, ret).await,
                None => Ok(()),
            };
            match r {
                Ok(()) => {
                    if !explicit {
                        if let Some(s) = st.three.as_deref_mut() {
                            self.conn.ft3_sync(name, s, true).await?;
                        }
                        self.conn.pager.drive_commit().await?;
                    } else {
                        self.conn.fts.push(st);
                    }
                    self.conn.env.finish(true);
                    Ok(())
                }
                Err(e) => {
                    let kept = conflict == ConflictAction::Fail
                        && matches!(
                            e,
                            Error::Schema {
                                kind: SchemaKind::Fts4Constraint,
                            }
                        );
                    if kept {
                        self.conn.fts.push(st);
                    } else if let Some(s) = snapshot {
                        self.conn.fts.push(s);
                    }
                    Err(e)
                }
            }
        })
    }

    async fn ft3_write(
        &mut self,
        t: &mut Tab3,
        st: &mut Ft3,
        work: AVec<Work>,
        conflict: ConflictAction,
        ret: &[RExpr],
    ) -> Result<(), S::Error> {
        let n = t.cfg.cols.len();
        let replace = conflict == ConflictAction::Replace;
        for (old, new) in work.into_iter() {
            let Some((rid, vals, ..)) = new else {
                self.ft3_update(t, st, old, None, false).await?;
                self.conn.env.note_change();
                continue;
            };
            let rid = if old.is_none() {
                Self::ft_insert_rowid(&rid)?
            } else {
                rid
            };
            if old.is_none() && !ret.is_empty() {
                let mut rd = RowData::empty();
                rd.vals = vals.clone();
                let r = match rid {
                    OwnedValue::Integer(r) => r,
                    _ => -1,
                };
                rd.rowids.push(Some(r));
                let v = self.eval_returning(ret, &rd).await?;
                self.ret_rows.push(v);
                self.ret_rowids.push(Some(r));
            }
            if let (None, Some(z)) = (old, vals.as_slice().get(n).and_then(text_of)) {
                self.ft3_special(t, st, z.as_slice()).await?;
                self.conn.env.last_rowid.set(0);
                self.conn.env.note_change();
                continue;
            }
            let r = self
                .ft3_update(t, st, old, Some((&rid, vals.as_slice())), replace)
                .await;
            match r {
                Ok(id) => match (old, id) {
                    (None, Some(id)) => self.conn.note_insert(0, id),
                    _ => self.conn.env.note_change(),
                },
                Err(Error::Schema {
                    kind: SchemaKind::Fts4Constraint,
                }) if conflict == ConflictAction::Ignore => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------
    // Reads
    // -----------------------------------------------------------

    /// `fts3FilterMethod` over source `vt`: its rows (the columns,
    /// the table column, docid, language id and handle), and the
    /// error met after them.
    #[allow(clippy::type_complexity)]
    pub(super) fn ft3_filter<'x>(
        &'x mut self,
        vt: &'x VtSrc,
        argv: &'x [OwnedValue],
        need: Option<usize>,
    ) -> Fut<'x, Result<(VRows, Option<Error<S::Error>>), S::Error>> {
        Box::pin(async move {
            let cfg = Rc::new(vt.tab.fts3.as_deref().ok_or(corrupt())?.clone());
            let n = cfg.cols.len();
            let t = self.conn.ft3_tab(vt.name.as_slice(), &cfg)?;
            let search = (vt.idx_num & 0xffff) as usize;
            let mut args = argv.iter();
            let mut take = |on: bool| if on { args.next().cloned() } else { None };
            let cons = take(search != 0).unwrap_or(OwnedValue::Null);
            let langid = take(vt.idx_num & crate::vtab::FTS3_LANGID != 0);
            let ge = take(vt.idx_num & crate::vtab::FTS3_GE != 0);
            let le = take(vt.idx_num & crate::vtab::FTS3_LE != 0);
            // `fts3DocidRange`.
            let bound = |v: &Option<OwnedValue>, d: i64| match v {
                Some(OwnedValue::Integer(i)) => *i,
                Some(OwnedValue::Text(b)) => match crate::record::text_to_number(b.as_slice()) {
                    Some(OwnedValue::Integer(i)) => i,
                    _ => d,
                },
                _ => d,
            };
            let (lo, hi) = (bound(&ge, i64::MIN), bound(&le, i64::MAX));
            let desc = match vt.idx_str.as_slice().first() {
                Some(c) => *c == b'D',
                None => cfg.desc,
            };
            let mut query = None;
            let mut rows: AVec<Content> = AVec::new();
            if search == 1 {
                // (The planner does not check the constraint again.)
                if let Ok(OwnedValue::Integer(id)) = Self::ft_insert_rowid(&cons)
                    && rowid_cmp(id, &cons, Op::Eq)
                {
                    rows = self.ft3_content(&t, Some(id)).await?;
                }
            } else if search == 0 {
                rows = self.ft3_content(&t, None).await?;
                crate::arena::sort_by(rows.as_mut_slice(), &mut |a, b| {
                    crate::fts3::doclist::order(desc, a.0, b.0)
                });
            } else {
                let lang = langid.as_ref().map_or(0, int64_value) as i32;
                let Some(z) = text_of(&cons) else {
                    return Ok((AVec::new(), None));
                };
                let e = Ft3Expr::parse(
                    z.as_slice(),
                    &cfg.tok,
                    cfg.cols.as_slice(),
                    cfg.fts4,
                    search - 2,
                )
                .map_err(|e| {
                    let kind = SchemaKind::Fts4Query;
                    let notes = &self.conn.env.notes;
                    match e {
                        ExprErr::Syntax => notes.note(
                            kind,
                            &[b"malformed MATCH expression: [", cstr(z.as_slice()), b"]"],
                        ),
                        ExprErr::TooLarge => notes.note(
                            kind,
                            &[b"FTS expression tree is too large (maximum depth 12)"],
                        ),
                    }
                    ft_err(kind)
                })?;
                let Some(e) = e else {
                    return Ok((AVec::new(), None));
                };
                query = Some((self.ft3_query(&t, e, lang, desc).await?, lang));
            }
            let shared = |query: Option<Query>, doctotal: Option<AVec<u8>>| {
                Rc::new(AuxTab {
                    cfg: cfg.clone(),
                    query,
                    doctotal,
                    stats: core::cell::RefCell::default(),
                    format: core::cell::RefCell::default(),
                    optimized: core::cell::Cell::new(false),
                })
            };
            let mut out = AVec::new();
            let mut tab = None;
            let Some((q, lang)) = query else {
                for (id, vals, l) in rows.into_iter() {
                    if id < lo || id > hi {
                        continue;
                    }
                    let tab = tab.get_or_insert_with(|| shared(None, None)).clone();
                    if out.is_empty() && vt.optimize {
                        tab.optimized.set(self.conn.ft3_optimize_now(&t).await?);
                    }
                    let l = match (&cfg.langid, l) {
                        (Some(_), l) => l,
                        (None, _) => OwnedValue::Integer(0),
                    };
                    self.ft3_out(&mut out, id, vals, l, tab, None, None, false)?;
                    if need.is_some_and(|n| out.len() >= n) {
                        break;
                    }
                }
                return Ok((out, None));
            };
            // A row's text and sizes are read when something shows them.
            let read = vt.content_used || vt.aux_used;
            let totals = if vt.aux_used {
                match self.conn.ft3_stat(&t, STAT_TOTALS).await? {
                    Some(OwnedValue::Blob(b)) => Some(b),
                    _ => None,
                }
            } else {
                None
            };
            let tab = shared(Some(q), totals);
            let q = tab.query.as_ref().ok_or(corrupt())?;
            let mut cur = q.start();
            loop {
                if let Err(e) = ck(q.next(&mut cur)) {
                    return Ok((out, Some(e)));
                }
                if cur.eof || (if desc { cur.docid < lo } else { cur.docid > hi }) {
                    break;
                }
                let id = cur.docid;
                if id < lo || id > hi {
                    continue;
                }
                if out.is_empty() && vt.optimize {
                    tab.optimized.set(self.conn.ft3_optimize_now(&t).await?);
                }
                let mut vals = AVec::new();
                let mut missing = true;
                let bare = cfg.content.as_ref().is_some_and(AVec::is_empty);
                if read && !(bare && !vt.content_used) {
                    match self.ft3_content(&t, Some(id)).await?.into_iter().next() {
                        Some(r) => {
                            missing = false;
                            vals = r.1;
                        }
                        None if vt.content_used && cfg.content.is_none() => {
                            return Ok((out, Some(corrupt())));
                        }
                        None => {}
                    }
                }
                if vals.is_empty() {
                    vals = AVec::filled(OwnedValue::Null, n);
                }
                let mut size = None;
                if let (Some(root), true) = (t.docsize, vt.aux_used)
                    && let Some(p) = btree::seek_rowid(&mut self.conn.pager, root, id).await?
                    && let OwnedValue::Blob(b) = field::<S::Error>(p.as_slice(), 1)?
                {
                    size = Some(b);
                }
                let l = OwnedValue::Integer(i64::from(lang));
                let c = vt.aux_used.then(|| cur.clone());
                self.ft3_out(&mut out, id, vals, l, tab.clone(), c, size, missing)?;
                if need.is_some_and(|n| out.len() >= n) {
                    break;
                }
            }
            Ok((out, None))
        })
    }

    /// One result row, and its auxiliary functions' data.
    #[allow(clippy::too_many_arguments)]
    fn ft3_out(
        &self,
        out: &mut VRows,
        id: i64,
        vals: AVec<OwnedValue>,
        lang: OwnedValue,
        tab: Rc<AuxTab>,
        cur: Option<crate::fts3::eval::Cursor>,
        docsize: Option<AVec<u8>>,
        missing: bool,
    ) -> Result<(), S::Error> {
        let mut fr = self
            .conn
            .env
            .fts_rows
            .try_borrow_mut()
            .map_err(|_| corrupt())?;
        let mut row = vals.clone();
        row.push(OwnedValue::Null);
        row.push(OwnedValue::Integer(id));
        row.push(lang);
        row.push(OwnedValue::Integer(fr.len() as i64));
        fr.push(crate::fts5::aux::Slot::Three(AuxRow {
            tab,
            cur,
            texts: vals,
            docsize,
            missing,
        }));
        out.push((row, Some(id)));
        Ok(())
    }

    /// The doclists of `e`'s phrases (`fts3EvalStart`). On an fts4
    /// table with its own content, a token whose doclist costs more
    /// to read than the rows the cheaper tokens leave is deferred
    /// (`fts3EvalSelectDeferred`): the rows come from the others.
    async fn ft3_query(
        &mut self,
        t: &Tab3,
        e: Ft3Expr,
        lang: i32,
        desc: bool,
    ) -> Result<Query, S::Error> {
        /// A token: its phrase and place, its AND/NEAR group and cost.
        struct Cost {
            node: usize,
            tok: usize,
            group: usize,
            ovfl: i64,
            used: bool,
        }
        let d = t.cfg.desc;
        let ncol = t.cfg.cols.len();
        // Every token's rows, by phrase.
        let mut all: AVec<AVec<Rows>> = AVec::new();
        let mut costs: AVec<Cost> = AVec::new();
        let mut ovfl: AVec<AVec<i64>> = AVec::new();
        for node in e.nodes.iter() {
            let mut rs = AVec::new();
            let mut ov = AVec::new();
            if let Kind::Phrase(toks, col) = &node.kind {
                for tk in toks.iter() {
                    let (r, o) = self.conn.ft3_token(t, lang, tk).await?;
                    rs.push(ck(r.filter((*col < ncol).then_some(*col), tk.first))?);
                    ov.push(o);
                }
            }
            all.push(rs);
            ovfl.push(ov);
        }
        // `fts3EvalTokenCosts`: the tokens in query order, without
        // those NOT excludes; an OR's sides are groups of their own.
        let mut groups = 1;
        let mut todo: AVec<(usize, usize)> = AVec::new();
        todo.push((e.root, 0));
        while let Some((x, g)) = todo.pop() {
            match (&e.nodes[x].kind, e.nodes[x].kids) {
                (Kind::Phrase(toks, _), _) => {
                    for k in 0..toks.len() {
                        costs.push(Cost {
                            node: x,
                            tok: k,
                            group: g,
                            ovfl: ovfl[x][k],
                            used: false,
                        });
                    }
                }
                (Kind::Not, _) | (_, None) => {}
                (Kind::Or, Some((l, r))) => {
                    groups += 2;
                    todo.push((r, groups - 1));
                    todo.push((l, groups - 2));
                }
                (_, Some((l, r))) => {
                    todo.push((r, g));
                    todo.push((l, g));
                }
            }
        }
        // The phrases whose doclist choosing them read whole.
        let mut whole: AVec<usize> = AVec::new();
        let mut defer: AVec<(usize, usize)> = AVec::new();
        let ntok: usize = all.iter().map(AVec::len).sum();
        if t.cfg.fts4 && t.cfg.content.is_none() && ntok > 1 {
            for g in 0..groups {
                let sum: i64 = costs.iter().filter(|c| c.group == g).map(|c| c.ovfl).sum();
                let n = costs.iter().filter(|c| c.group == g).count();
                if sum == 0 || n < 2 {
                    continue;
                }
                // `fts3EvalAverageDocsize`.
                let b = blob(self.conn.ft3_stat(t, STAT_TOTALS).await?.as_ref());
                let mut i = 0;
                let docs = get_varint(b.as_slice(), &mut i);
                let mut bytes = 0;
                while i < b.len() {
                    bytes = get_varint(b.as_slice(), &mut i);
                }
                if docs == 0 || bytes == 0 {
                    return Err(corrupt());
                }
                let pgsz = i64::from(self.conn.pager.page_size());
                let size = (bytes / docs + pgsz) / pgsz;
                let mut merged: AVec<(usize, usize, Rows)> = AVec::new();
                let mut est = 0;
                let mut load = 1i64;
                for k in 0..n {
                    let mut best: Option<usize> = None;
                    for (i, c) in costs.iter().enumerate() {
                        if c.group == g && !c.used && best.is_none_or(|b| c.ovfl < costs[b].ovfl) {
                            best = Some(i);
                        }
                    }
                    let Some(b) = best else {
                        break;
                    };
                    let c = &mut costs[b];
                    c.used = true;
                    let quarter = load / 4;
                    if k > 0 && c.ovfl >= (est + quarter - 1) / quarter * size {
                        defer.push((c.node, c.tok));
                        continue;
                    }
                    if k < 12 {
                        load *= 4;
                    }
                    if k == 0 || (all[c.node].len() > 1 && k != n - 1) {
                        // `fts3EvalPhraseMergeToken`.
                        let r = all[c.node][c.tok].clone();
                        let r = match merged.iter().position(|m| m.0 == c.node) {
                            Some(i) => {
                                let m = &merged[i];
                                let j = ck(join(&m.2, m.1, &r, c.tok, d))?;
                                let count = j.ids.len() as i64;
                                merged[i] = (c.node, m.1.max(c.tok), j);
                                count
                            }
                            None => {
                                let count = r.ids.len() as i64;
                                whole.push(c.node);
                                merged.push((c.node, c.tok, r));
                                count
                            }
                        };
                        if k == 0 || r < est {
                            est = r;
                        }
                    }
                }
            }
        }
        let mut leaves = AVec::new();
        for (x, rs) in all.iter().enumerate() {
            let phrase = |skip: bool| -> Core<Rows> {
                let mut acc: Option<(Rows, usize)> = None;
                for (k, r) in rs.iter().enumerate() {
                    if skip && defer.iter().any(|f| *f == (x, k)) {
                        continue;
                    }
                    acc = Some(match acc {
                        None => (r.clone(), k),
                        Some((a, i)) => (a.phrase(r, (k - i) as i64, d)?, k),
                    });
                }
                Ok(acc.map(|a| a.0).unwrap_or_default())
            };
            let nd = defer.iter().filter(|f| f.0 == x).count();
            let rows = Rc::new(ck(phrase(true))?);
            // `fts3EvalPhraseStart`: read from the index row by row.
            let incr = desc == d
                && rs.len() <= 4
                && nd < rs.len()
                && !whole.as_slice().contains(&x)
                && matches!(&e.nodes[x].kind, Kind::Phrase(toks, _) if toks.iter().enumerate().all(|(k, tok)| {
                    !tok.first
                        && (!tok.prefix
                            || t.cfg.prefix.as_slice().contains(&(tok.text.len() as i32))
                            || defer.as_slice().contains(&(x, k)))
                }));
            leaves.push(Leaf {
                incr,
                full: if nd > 0 {
                    Some(Rc::new(ck(phrase(false))?))
                } else {
                    None
                },
                rows,
                deferred: nd > 0 && nd == rs.len(),
            });
        }
        Ok(Query::new(e, leaves, d, desc))
    }

    /// `fts4aux`: the terms of the fts3 / fts4 table it names, over
    /// all columns and per column (`fts3auxFilterMethod`).
    pub(super) fn ft3_aux_rows<'x>(
        &'x mut self,
        vt: &'x VtSrc,
        argv: &'x [OwnedValue],
        need: Option<usize>,
    ) -> Fut<'x, Result<VRows, S::Error>> {
        Box::pin(async move {
            let d = self.conn.ft3_dir(vt.tab.schema.as_slice())?;
            let eq = vt.idx_num & 1 != 0;
            let (ge, le) = (vt.idx_num & 2 != 0, vt.idx_num & 4 != 0);
            let nterm = usize::from(eq) + usize::from(ge) + usize::from(le);
            let lang = argv.get(nterm).map_or(0, int64_value) as i32;
            let lang = lang.max(0);
            let text = |on: bool, i: usize| {
                (on && matches!(argv.first(), Some(OwnedValue::Text(_)))).then(|| {
                    let z = blob(argv.get(i));
                    copy_vec(cstr(z.as_slice()))
                })
            };
            let from = text(eq || ge, 0);
            let stop = text(le, usize::from(ge));
            let mut out = AVec::new();
            let want = match &from {
                Some(k) if eq => Want::Term(k.as_slice()),
                Some(k) => Want::From(k.as_slice()),
                None if eq => return Ok(out),
                None => Want::All,
            };
            let lo = seg::abs_level(lang, 1, 0, 0);
            let mut m = self
                .conn
                .ft3_open(d, lo, lo + seg::MAX_LEVEL - 1, None, want)
                .await?;
            while let Some(dl) = self.conn.ft3_step(d, &mut m, false, true).await? {
                if stop
                    .as_ref()
                    .is_some_and(|s| m.term.as_slice() > s.as_slice())
                {
                    break;
                }
                // (documents, occurrences): all, then per column.
                let mut n: AVec<(i64, i64)> = AVec::filled((0, 0), 1);
                let r = ck(Rows::read(dl.as_slice(), false))?;
                for i in 0..r.ids.len() {
                    n[0].0 += 1;
                    let mut last = None;
                    for p in ck(r.list(i))?.iter() {
                        let c = (p >> 32) as usize + 1;
                        if c > 32768 {
                            return Err(corrupt());
                        }
                        while n.len() <= c {
                            n.push((0, 0));
                        }
                        n[0].1 += 1;
                        n[c].1 += 1;
                        n[c].0 += i64::from(last != Some(c));
                        last = Some(c);
                    }
                }
                for (c, (docs, occ)) in n.iter().enumerate().filter(|(c, x)| *c == 0 || x.0 > 0) {
                    let mut row = AVec::new();
                    row.push(OwnedValue::Text(m.term.clone()));
                    row.push(match c {
                        0 => OwnedValue::Text(copy_vec(b"*")),
                        c => OwnedValue::Integer(c as i64 - 1),
                    });
                    row.push(OwnedValue::Integer(*docs));
                    row.push(OwnedValue::Integer(*occ));
                    row.push(OwnedValue::Integer(i64::from(lang)));
                    out.push((row, Some(out.len() as i64 + 1)));
                }
                if need.is_some_and(|n| out.len() >= n) {
                    break;
                }
            }
            Ok(out)
        })
    }
}

/// `fts3tokenize`'s rows: the tokens of `input` (`fts3tokFilterMethod`).
pub(super) fn ft3_tokens<E>(vt: &VtSrc, argv: &[OwnedValue]) -> Result<VRows, E> {
    let (Some(tok), 1) = (&vt.tab.tok3, vt.idx_num) else {
        return Err(logic());
    };
    let mut out: VRows = AVec::new();
    let input = argv.first().cloned().unwrap_or(OwnedValue::Null);
    let Some(z) = text_of(&input) else {
        return Ok(out);
    };
    let z = cstr(z.as_slice());
    let text = OwnedValue::Text(copy_vec(z));
    tok.tokenize(z, &mut |t: &[u8], s, e| {
        let n = out.len() as i64;
        let mut row = AVec::new();
        row.push(text.clone());
        row.push(OwnedValue::Text(copy_vec(t)));
        for v in [s as i64, e as i64, n] {
            row.push(OwnedValue::Integer(v));
        }
        out.push((row, Some(n + 1)));
        true
    });
    Ok(out)
}

/// An error message from its parts.
fn message(parts: &[&[u8]]) -> AVec<u8> {
    let mut m = AVec::new();
    for p in parts {
        m.extend_from_slice(p);
    }
    m
}

/// The rows where tokens `i` (`a`) and `k` (`b`) of a phrase are at
/// their distance, with the later one's positions.
fn join(a: &Rows, i: usize, b: &Rows, k: usize, desc: bool) -> Core<Rows> {
    if i < k {
        a.phrase(b, (k - i) as i64, desc)
    } else {
        b.phrase(a, (i - k) as i64, desc)
    }
}
