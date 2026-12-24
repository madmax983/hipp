//! The index's segments (`fts3_write.c`): the pending terms, the
//! reader of a segment's leaves, the merge of several segments'
//! doclists, and the builders of new segments, whole ones
//! ([`SegWriter`]) and ones that grow by steps ([`IncrWriter`]).
//!
//! A segment is a B-tree of its own, its nodes in `%_segments` rows
//! numbered in a run and its root in `%_segdir`. A leaf is entries
//! `<prefix> <suffix> term <n> doclist` (the first entry's prefix, 0,
//! doubles as the leaf's height); an interior node is its height, its
//! leftmost child's block number and the terms that part its
//! children.

use super::doclist::{Corrupt, get_len, get_varint, order, put_varint, skip_poslist, varint_len};
use crate::arena::AVec;

/// The segments of a level that make a merge due.
pub const MERGE_COUNT: i64 = 16;
/// The levels of one index.
pub const MAX_LEVEL: i64 = 1024;
/// The levels an appendable segment has room for.
const MAX_HEIGHT: usize = 16;
/// The bytes of a node the page size leaves unused.
pub const NODE_SLACK: usize = 35;
/// The pin's `sizeof(Fts3HashElem)`, part of a pending term's cost.
const ELEM: i64 = 40;

type Res<T> = Result<T, Corrupt>;

fn copy(z: &[u8]) -> AVec<u8> {
    let mut v = AVec::new();
    v.extend_from_slice(z);
    v
}

/// The length of the common prefix (`fts3PrefixCompress`).
fn common(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

// ---------------------------------------------------------------
// Pending terms
// ---------------------------------------------------------------

/// A term's doclist as rows arrive (`PendingList`).
#[derive(Debug, Clone)]
struct Pend {
    key: AVec<u8>,
    /// The doclist without its last list's end.
    data: AVec<u8>,
    docid: i64,
    col: i64,
    pos: i64,
}

/// One index's pending terms (`Fts3Index::hPending`).
#[derive(Debug, Clone, Default)]
pub struct Pending {
    e: AVec<Pend>,
    /// The entries in term order.
    order: AVec<u32>,
}

impl Pending {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.e.is_empty()
    }

    fn at(&self, i: usize) -> &Pend {
        &self.e[self.order[i] as usize]
    }

    fn find(&self, key: &[u8]) -> Result<usize, usize> {
        self.order
            .as_slice()
            .binary_search_by(|i| self.e[*i as usize].key.as_slice().cmp(key))
    }

    /// Token `key` at position `pos` of column `col` of row `docid`
    /// (`col` -1: the row is deleted). Returns how many bytes the
    /// pending terms grew by (`fts3PendingTermsAddOne`).
    pub fn add(&mut self, key: &[u8], docid: i64, col: i64, pos: i64) -> i64 {
        let mut grew = 0;
        let i = match self.find(key) {
            Ok(i) => self.order[i] as usize,
            Err(at) => {
                let i = self.e.len();
                self.order.insert_at(at, i as u32);
                self.e.push(Pend {
                    key: copy(key),
                    data: AVec::new(),
                    docid: 0,
                    col: 0,
                    pos: 0,
                });
                grew = key.len() as i64 + ELEM;
                i
            }
        };
        let p = &mut self.e[i];
        let was = p.data.len();
        if was == 0 || p.docid != docid {
            if was > 0 {
                p.data.push(0);
            }
            put_varint(&mut p.data, docid.wrapping_sub(p.docid));
            p.docid = docid;
            p.col = -1;
            p.pos = 0;
        }
        if col > 0 && p.col != col {
            p.data.push(1);
            put_varint(&mut p.data, col);
            p.col = col;
            p.pos = 0;
        }
        if col >= 0 {
            put_varint(&mut p.data, 2 + pos - p.pos);
            p.pos = pos;
        }
        grew + (p.data.len() - was) as i64
    }

    /// The doclists of `key`, or of every term that starts with it
    /// (`sqlite3Fts3SegReaderPending`), in term order.
    #[must_use]
    pub fn select(&self, key: &[u8], prefix: bool) -> AVec<(AVec<u8>, AVec<u8>)> {
        let from = self.find(key).unwrap_or_else(|i| i);
        let mut out = AVec::new();
        for i in from..self.order.len() {
            let p = self.at(i);
            if !p.key.as_slice().starts_with(key) || !(prefix || p.key.len() == key.len()) {
                break;
            }
            let mut d = p.data.clone();
            d.push(0);
            out.push((p.key.clone(), d));
        }
        out
    }
}

// ---------------------------------------------------------------
// Reading
// ---------------------------------------------------------------

/// A segment being read term by term (`Fts3SegReader`).
#[derive(Debug, Clone, Default)]
pub struct Seg {
    /// The place among the segments read together: the larger, the
    /// newer.
    pub age: usize,
    /// Reads one term: the reader ends after it.
    pub lookup: bool,
    /// The pending terms, when that is what it reads.
    pending: Option<AVec<(AVec<u8>, AVec<u8>)>>,
    npend: usize,
    /// The leaves still to read, and the segment's block run.
    pub cur: i64,
    pub leaf_end: i64,
    pub start: i64,
    pub end: i64,
    node: AVec<u8>,
    at: usize,
    pub eof: bool,
    pub term: AVec<u8>,
    /// The doclist's place in `node`.
    dl: (usize, usize),
}

impl Seg {
    /// The reader of the segment of a `%_segdir` row
    /// (`sqlite3Fts3SegReaderNew`).
    ///
    /// # Errors
    /// Leaves with no first block.
    pub fn new(age: usize, start: i64, leaf_end: i64, end: i64, root: &[u8]) -> Res<Self> {
        if start == 0 && leaf_end != 0 {
            return Err(Corrupt);
        }
        Ok(Self {
            age,
            cur: start.wrapping_sub(1),
            leaf_end: if start == 0 { -1 } else { leaf_end },
            start,
            end,
            node: if start == 0 { copy(root) } else { AVec::new() },
            ..Self::default()
        })
    }

    /// The reader of pending terms.
    #[must_use]
    pub fn pending(terms: AVec<(AVec<u8>, AVec<u8>)>) -> Self {
        Self {
            age: usize::MAX,
            cur: 0,
            leaf_end: -1,
            pending: Some(terms),
            ..Self::default()
        }
    }

    #[must_use]
    pub const fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// The whole segment is its root.
    #[must_use]
    pub const fn root_only(&self) -> bool {
        self.start == 0
    }

    /// The current doclist.
    #[must_use]
    pub fn doclist(&self) -> &[u8] {
        match &self.pending {
            Some(p) => p.as_slice()[self.npend - 1].1.as_slice(),
            None => &self.node.as_slice()[self.dl.0..self.dl.1],
        }
    }

    /// Step to the next term (`fts3SegReaderNext`). False: the next
    /// leaf is wanted ([`Self::cur`] + 1), to be given to
    /// [`Self::feed`].
    ///
    /// # Errors
    /// A malformed leaf.
    pub fn step(&mut self) -> Res<bool> {
        if self.eof {
            return Ok(true);
        }
        if let Some(p) = &self.pending {
            match p.as_slice().get(self.npend) {
                Some((k, _)) => self.term = k.clone(),
                None => self.eof = true,
            }
            self.npend += 1;
            return Ok(true);
        }
        let a = self.node.as_slice();
        let mut i = self.at;
        if i >= a.len() {
            self.eof = self.cur >= self.leaf_end;
            return Ok(self.eof);
        }
        let np = get_len(a, &mut i)?;
        let ns = get_len(a, &mut i)?;
        if ns == 0 || a.len() - i < ns || np > self.term.len() {
            return Err(Corrupt);
        }
        self.term.truncate(np);
        self.term.extend_from_slice(&a[i..i + ns]);
        i += ns;
        let n = get_len(a, &mut i)?;
        if n == 0 || n > a.len() - i || a[i + n - 1] != 0 {
            return Err(Corrupt);
        }
        self.dl = (i, i + n);
        self.at = i + n;
        Ok(true)
    }

    /// The next leaf's content.
    pub fn feed(&mut self, node: AVec<u8>) {
        self.cur += 1;
        self.node = node;
        self.at = 0;
    }
}

/// One doclist of a merge, row by row.
struct Rows<'a> {
    a: &'a [u8],
    i: usize,
    id: i64,
    list: (usize, usize),
    first: bool,
    done: bool,
}

impl<'a> Rows<'a> {
    fn new(a: &'a [u8], desc: bool) -> Res<Self> {
        let mut r = Self {
            a,
            i: 0,
            id: 0,
            list: (0, 0),
            first: true,
            done: false,
        };
        r.next(desc)?;
        Ok(r)
    }

    fn next(&mut self, desc: bool) -> Res<()> {
        // (Lists of older versions end in more than one 0.)
        while !self.first && self.a.get(self.i) == Some(&0) {
            self.i += 1;
        }
        if self.i >= self.a.len() {
            self.done = true;
            return Ok(());
        }
        let d = get_varint(self.a, &mut self.i);
        self.id = if desc && !self.first {
            self.id.wrapping_sub(d)
        } else {
            self.id.wrapping_add(d)
        };
        self.first = false;
        let e = skip_poslist(self.a, self.i)?;
        self.list = (self.i, e);
        self.i = e;
        Ok(())
    }
}

/// `a`, an ascending doclist, as a descending one (the pending terms
/// of an `order=desc` table).
///
/// # Errors
/// A malformed doclist.
pub fn reverse(a: &[u8]) -> Res<AVec<u8>> {
    let mut rows: AVec<(i64, usize, usize)> = AVec::new();
    let mut r = Rows::new(a, false)?;
    while !r.done {
        rows.push((r.id, r.list.0, r.list.1));
        r.next(false)?;
    }
    let mut out = AVec::new();
    let mut prev = None;
    for (id, s, e) in rows.iter().rev() {
        put_varint(&mut out, prev.map_or(*id, |p: i64| p.wrapping_sub(*id)));
        prev = Some(*id);
        out.extend_from_slice(&a[*s..*e]);
    }
    Ok(out)
}

/// The doclists of one term, the newest segment's first, as one: a
/// row's list is its newest one. With `drop_empty`, rows with no
/// positions (deletions) go (`sqlite3Fts3SegReaderStep`).
///
/// # Errors
/// A malformed doclist, or docids out of order.
pub fn merge(lists: &[&[u8]], desc: bool, drop_empty: bool) -> Res<AVec<u8>> {
    let mut out = AVec::new();
    let mut rs: AVec<Rows<'_>> = AVec::new();
    for l in lists {
        rs.push(Rows::new(l, desc)?);
    }
    let mut prev = None;
    loop {
        let mut best: Option<(i64, &[u8])> = None;
        for r in rs.iter().filter(|r| !r.done) {
            if best.is_none_or(|b| order(desc, r.id, b.0).is_lt()) {
                best = Some((r.id, &r.a[r.list.0..r.list.1]));
            }
        }
        let Some((id, list)) = best else {
            return Ok(out);
        };
        for r in rs.as_mut_slice().iter_mut() {
            if !r.done && r.id == id {
                r.next(desc)?;
            }
        }
        if drop_empty && list.len() <= 1 {
            continue;
        }
        let d = match prev {
            None => id,
            Some(p) if order(desc, p, id).is_ge() => return Err(Corrupt),
            Some(p) if desc => i64::wrapping_sub(p, id),
            Some(p) => id.wrapping_sub(p),
        };
        prev = Some(id);
        put_varint(&mut out, d);
        out.extend_from_slice(list);
    }
}

/// The children of interior node `a` that can hold `term` and, when a
/// prefix is looked for, the last that can hold a term it starts
/// (`fts3ScanInteriorNode`); and the node's height.
///
/// # Errors
/// A malformed node.
pub fn children(a: &[u8], term: &[u8]) -> Res<(i64, i64, i64)> {
    let mut i = 0;
    let h = get_varint(a, &mut i);
    let mut child = get_varint(a, &mut i);
    if i > a.len() || !(1..=48).contains(&h) {
        return Err(Corrupt);
    }
    let mut buf: AVec<u8> = AVec::new();
    let (mut lo, mut first) = (None, true);
    while i < a.len() {
        let np = if first { 0 } else { get_len(a, &mut i)? };
        first = false;
        let ns = get_len(a, &mut i)?;
        if np > buf.len() || ns == 0 || ns > a.len() - i {
            return Err(Corrupt);
        }
        buf.truncate(np);
        buf.extend_from_slice(&a[i..i + ns]);
        i += ns;
        let n = buf.len().min(term.len());
        let c = term[..n].cmp(&buf.as_slice()[..n]);
        if lo.is_none() && (c.is_lt() || (c.is_eq() && buf.len() > term.len())) {
            lo = Some(child);
        }
        if c.is_lt() {
            break;
        }
        child = child.wrapping_add(1);
    }
    Ok((lo.unwrap_or(child), child, h))
}

/// `fts3ReadEndBlockField`: a `%_segdir.end_block` as the last block
/// and the size of the segment's leaves (negative while it grows).
#[must_use]
pub fn end_block(z: &[u8]) -> (i64, i64) {
    let num = |i: &mut usize| {
        let mut v = 0u64;
        while let Some(c) = z.get(*i).filter(|c| c.is_ascii_digit()) {
            v = v.wrapping_mul(10).wrapping_add(u64::from(c - b'0'));
            *i += 1;
        }
        v as i64
    };
    let mut i = 0;
    let end = num(&mut i);
    while z.get(i) == Some(&b' ') {
        i += 1;
    }
    let neg = z.get(i) == Some(&b'-');
    i += usize::from(neg);
    let n = num(&mut i);
    (end, if neg { n.wrapping_neg() } else { n })
}

/// The absolute level of level `level` of index `index`
/// (`getAbsoluteLevel`).
#[must_use]
pub fn abs_level(langid: i32, nindex: usize, index: usize, level: i64) -> i64 {
    (i64::from(langid) * nindex as i64 + index as i64) * MAX_LEVEL + level
}

// ---------------------------------------------------------------
// Writing a segment
// ---------------------------------------------------------------

/// An interior node being built (`SegmentNode`), without its height
/// and leftmost child.
#[derive(Debug, Clone, Default)]
struct INode {
    data: AVec<u8>,
    n: i64,
}

/// One height of the tree: its nodes, and the last one's last term.
#[derive(Debug, Clone, Default)]
struct Layer {
    nodes: AVec<INode>,
    term: AVec<u8>,
}

/// The root and extent of a finished segment.
#[derive(Debug, Clone, Default)]
pub struct Built {
    pub start: i64,
    pub leaf_end: i64,
    pub end: i64,
    /// The bytes of leaf data.
    pub size: i64,
    pub root: AVec<u8>,
}

/// Builds a segment from its terms in order (`SegmentWriter`).
#[derive(Debug, Clone)]
pub struct SegWriter {
    node_size: usize,
    layers: AVec<Layer>,
    first: i64,
    free: i64,
    term: AVec<u8>,
    leaf: AVec<u8>,
    size: i64,
}

/// Append `<n> suffix`, after `<prefix>` unless it is a node's first.
fn put_term(out: &mut AVec<u8>, prev: &[u8], term: &[u8], first: bool) -> Res<()> {
    let np = common(prev, term);
    if np >= term.len() {
        return Err(Corrupt);
    }
    if !first {
        put_varint(out, np as i64);
    }
    put_varint(out, (term.len() - np) as i64);
    out.extend_from_slice(&term[np..]);
    Ok(())
}

/// The bytes `<prefix> <suffix> suffix` takes.
fn term_size(prev: &[u8], term: &[u8]) -> Res<usize> {
    let np = common(prev, term);
    if np >= term.len() {
        return Err(Corrupt);
    }
    let ns = term.len() - np;
    Ok(varint_len(np as i64) + varint_len(ns as i64) + ns)
}

fn interior(height: usize, child: i64) -> AVec<u8> {
    let mut v = AVec::new();
    v.push(height as u8);
    put_varint(&mut v, child);
    v
}

impl SegWriter {
    /// A segment whose blocks run from `first`, of nodes of at most
    /// `node_size` bytes.
    #[must_use]
    pub fn new(node_size: usize, first: i64) -> Self {
        Self {
            node_size,
            layers: AVec::new(),
            first,
            free: first,
            term: AVec::new(),
            leaf: AVec::new(),
            size: 0,
        }
    }

    /// `fts3NodeAddTerm`, from the leaves' parents up.
    fn part(&mut self, term: &[u8]) -> Res<()> {
        let mut h = 0;
        loop {
            if h == self.layers.len() {
                let mut l = Layer::default();
                l.nodes.push(INode::default());
                self.layers.push(l);
            }
            let l = &mut self.layers[h];
            let k = l.nodes.len() - 1;
            let node = &mut l.nodes[k];
            // (The pin reserves 11 bytes for the height and child.)
            let req = 11 + node.data.len() + term_size(l.term.as_slice(), term)?;
            if node.n == 0 || req <= self.node_size {
                put_term(&mut node.data, l.term.as_slice(), term, node.n == 0)?;
                node.n += 1;
                l.term = copy(term);
                return Ok(());
            }
            l.nodes.push(INode::default());
            l.term.clear();
            h += 1;
        }
    }

    /// The next term with its doclist (`fts3SegWriterAdd`); a leaf it
    /// completes, to be written as the block given.
    ///
    /// # Errors
    /// Terms out of order.
    pub fn add(&mut self, term: &[u8], doclist: &[u8]) -> Res<Option<(i64, AVec<u8>)>> {
        let tail = varint_len(doclist.len() as i64) + doclist.len();
        let mut req = term_size(self.term.as_slice(), term)? + tail;
        let mut full = None;
        if !self.leaf.is_empty() && self.leaf.len() + req > self.node_size {
            if self.free == i64::MAX {
                return Err(Corrupt);
            }
            full = Some((self.free, core::mem::take(&mut self.leaf)));
            self.free += 1;
            let np = common(self.term.as_slice(), term);
            self.part(&term[..=np])?;
            self.term.clear();
            req = term_size(b"", term)? + tail;
        }
        self.size += req as i64;
        put_term(&mut self.leaf, self.term.as_slice(), term, false)?;
        put_varint(&mut self.leaf, doclist.len() as i64);
        self.leaf.extend_from_slice(doclist);
        self.term = copy(term);
        Ok(full)
    }

    /// The end of the segment (`fts3SegWriterFlush`): the blocks
    /// still to write, in order, and its `%_segdir` values.
    #[must_use]
    pub fn finish(mut self) -> (AVec<(i64, AVec<u8>)>, Built) {
        let mut out = AVec::new();
        let mut b = Built {
            size: self.size,
            ..Built::default()
        };
        if self.layers.is_empty() {
            b.root = self.leaf;
            return (out, b);
        }
        b.start = self.first;
        b.leaf_end = self.free;
        out.push((self.free, core::mem::take(&mut self.leaf)));
        self.free += 1;
        let mut child = self.first;
        let top = self.layers.len() - 1;
        for (h, l) in self.layers.into_iter().enumerate() {
            let next = self.free;
            for n in l.nodes.iter() {
                let mut d = interior(h + 1, child);
                d.extend_from_slice(n.data.as_slice());
                if h == top {
                    b.root = d;
                    b.end = self.free - 1;
                    break;
                }
                out.push((self.free, d));
                self.free += 1;
                child += n.n + 1;
            }
            child = next;
        }
        (out, b)
    }
}

// ---------------------------------------------------------------
// Incremental merges
// ---------------------------------------------------------------

/// A node read entry by entry (`NodeReader`), leaf or interior.
#[derive(Debug)]
pub struct NodeReader<'a> {
    a: &'a [u8],
    i: usize,
    pub term: AVec<u8>,
    /// The child left of [`Self::term`] (0 in a leaf).
    pub child: i64,
    dl: (usize, usize),
    pub eof: bool,
}

impl<'a> NodeReader<'a> {
    /// At node `a`'s first entry.
    ///
    /// # Errors
    /// A malformed node.
    pub fn new(a: &'a [u8]) -> Res<Self> {
        let mut r = Self {
            a,
            i: 1,
            term: AVec::new(),
            child: 0,
            dl: (0, 0),
            eof: false,
        };
        if a.first().is_some_and(|h| *h != 0) {
            r.child = get_varint(a, &mut r.i);
        }
        r.advance()?;
        Ok(r)
    }

    /// The next entry.
    ///
    /// # Errors
    /// A malformed node.
    pub fn advance(&mut self) -> Res<()> {
        let first = self.term.is_empty();
        if self.child != 0 && !first {
            self.child += 1;
        }
        if self.i >= self.a.len() {
            self.eof = true;
            return Ok(());
        }
        let np = if first {
            0
        } else {
            get_len(self.a, &mut self.i)?
        };
        let ns = get_len(self.a, &mut self.i)?;
        if np > self.term.len() || ns == 0 || ns > self.a.len() - self.i {
            return Err(Corrupt);
        }
        self.term.truncate(np);
        self.term.extend_from_slice(&self.a[self.i..self.i + ns]);
        self.i += ns;
        if self.child == 0 {
            let n = get_len(self.a, &mut self.i)?;
            if n > self.a.len() - self.i {
                return Err(Corrupt);
            }
            self.dl = (self.i, self.i + n);
            self.i += n;
        }
        Ok(())
    }

    /// To the end: the last term and the rightmost child.
    ///
    /// # Errors
    /// A malformed node.
    pub fn last(mut self) -> Res<(AVec<u8>, i64)> {
        while !self.eof {
            self.advance()?;
        }
        Ok((self.term, self.child))
    }
}

/// `fts3AppendToNode`.
fn append(node: &mut AVec<u8>, prev: &mut AVec<u8>, term: &[u8], dl: Option<&[u8]>) -> Res<()> {
    put_term(node, prev.as_slice(), term, prev.is_empty())?;
    if let Some(d) = dl {
        put_varint(node, d.len() as i64);
        node.extend_from_slice(d);
    }
    *prev = copy(term);
    Ok(())
}

/// Node `a` without the entries before `term` (`fts3TruncateNode`),
/// and the child to truncate next (0: `a` is a leaf).
///
/// # Errors
/// A malformed node.
pub fn truncate(a: &[u8], term: &[u8]) -> Res<(AVec<u8>, i64)> {
    let h = *a.first().ok_or(Corrupt)?;
    let start = |child: i64| {
        let mut v = AVec::new();
        v.push(h);
        if child != 0 {
            put_varint(&mut v, child);
        }
        v
    };
    let mut out: Option<(AVec<u8>, i64)> = None;
    let mut prev = AVec::new();
    let mut r = NodeReader::new(a)?;
    while !r.eof {
        if out.is_none() {
            let c = r.term.as_slice().cmp(term);
            if c.is_lt() || (h != 0 && c.is_eq()) {
                r.advance()?;
                continue;
            }
            out = Some((start(r.child), r.child));
        }
        if let Some((o, _)) = &mut out {
            let dl = (h == 0).then(|| &a[r.dl.0..r.dl.1]);
            append(o, &mut prev, r.term.as_slice(), dl)?;
        }
        r.advance()?;
    }
    Ok(out.unwrap_or_else(|| (start(r.child), r.child)))
}

/// One height of a segment that grows (`NodeWriter`).
#[derive(Debug, Clone, Default)]
struct NodeW {
    block: i64,
    key: AVec<u8>,
    data: AVec<u8>,
}

/// Builds or extends a segment whose block run was reserved for it
/// (`IncrmergeWriter`): each height has its own stretch of the run.
#[derive(Debug, Clone, Default)]
pub struct IncrWriter {
    node_size: usize,
    pub idx: i64,
    pub start: i64,
    pub end: i64,
    pub leaf_est: i64,
    pub work: i64,
    /// The bytes of leaf data; `no_size`: the segment had none noted.
    pub size: i64,
    pub no_size: bool,
    h: [NodeW; MAX_HEIGHT],
    /// The blocks to write.
    pub out: AVec<(i64, AVec<u8>)>,
}

impl IncrWriter {
    /// A new segment `idx` of the run `start ..= end`.
    #[must_use]
    pub fn new(node_size: usize, idx: i64, start: i64, end: i64, leaf_est: i64) -> Self {
        let mut w = Self {
            node_size,
            idx,
            start,
            end,
            leaf_est,
            ..Self::default()
        };
        for (i, n) in w.h.iter_mut().enumerate() {
            n.block = start + i as i64 * leaf_est;
        }
        w
    }

    /// Resume at node `data`, of height `h` and block `block` (`None`:
    /// the root, which keeps the block of its height). Returns its
    /// rightmost child.
    ///
    /// # Errors
    /// A malformed node.
    pub fn load(&mut self, h: usize, block: Option<i64>, data: AVec<u8>) -> Res<i64> {
        let (key, child) = NodeReader::new(data.as_slice())?.last()?;
        let n = self.h.get_mut(h).ok_or(Corrupt)?;
        if let Some(b) = block {
            n.block = b;
        }
        n.key = key;
        n.data = data;
        Ok(child)
    }

    /// `fts3IncrmergePush`: `term` parts the leaf just written from
    /// the next.
    fn push(&mut self, term: &[u8]) -> Res<()> {
        let mut ptr = self.h[0].block;
        for i in 1..MAX_HEIGHT {
            let n = &mut self.h[i];
            let need = term_size(n.key.as_slice(), term)?;
            if n.key.is_empty() || n.data.len() + need <= self.node_size {
                if n.data.is_empty() {
                    n.data = interior(i, ptr);
                }
                return append(&mut n.data, &mut n.key, term, None);
            }
            let full = core::mem::replace(&mut n.data, interior(i, ptr + 1));
            self.out.push((n.block, full));
            ptr = n.block;
            n.block += 1;
            n.key.clear();
        }
        Err(Corrupt)
    }

    /// The next term (`fts3IncrmergeAppend`).
    ///
    /// # Errors
    /// Terms out of order.
    pub fn add(&mut self, term: &[u8], doclist: &[u8]) -> Res<()> {
        let tail = varint_len(doclist.len() as i64) + doclist.len();
        let leaf = &mut self.h[0];
        let mut need = term_size(leaf.key.as_slice(), term)? + tail;
        if !leaf.data.is_empty()
            && leaf.data.len() + need > self.node_size
            && leaf.block < self.start + self.leaf_est
        {
            let np = common(leaf.key.as_slice(), term);
            let full = core::mem::take(&mut leaf.data);
            self.out.push((leaf.block, full));
            self.work += 1;
            self.push(&term[..=np])?;
            let leaf = &mut self.h[0];
            leaf.block += 1;
            leaf.key.clear();
            need = term_size(b"", term)? + tail;
        }
        self.size += need as i64;
        let leaf = &mut self.h[0];
        if leaf.data.is_empty() {
            leaf.data.push(0);
        }
        append(&mut leaf.data, &mut leaf.key, term, Some(doclist))
    }

    /// The nodes held (`fts3IncrmergeRelease`): the blocks to write
    /// are left in [`Self::out`]; the root and last leaf (`None`: the
    /// segment has no content).
    pub fn finish(&mut self) -> Option<(AVec<u8>, i64)> {
        let mut top = self.h.iter().rposition(|n| !n.data.is_empty())?;
        if top == 0 {
            self.h[1].data = interior(1, self.h[0].block);
            top = 1;
        }
        for n in &mut self.h[..top] {
            if !n.data.is_empty() {
                self.out.push((n.block, core::mem::take(&mut n.data)));
            }
        }
        Some((core::mem::take(&mut self.h[top].data), self.h[0].block))
    }
}

/// The `%_stat` incremental-merge hint: the last (level, segments)
/// pair off its end (`fts3IncrmergeHintPop`).
///
/// # Errors
/// A malformed hint.
pub fn hint_pop(h: &mut AVec<u8>) -> Res<(i64, i64)> {
    let a = h.as_slice();
    let mut i = a.len().checked_sub(1).ok_or(Corrupt)?;
    if a[i] & 0x80 != 0 {
        return Err(Corrupt);
    }
    let back = |mut i: usize| {
        while i > 0 && a[i - 1] & 0x80 != 0 {
            i -= 1;
        }
        i
    };
    i = back(i);
    i = back(i.checked_sub(1).ok_or(Corrupt)?);
    let mut j = i;
    let v = (get_varint(a, &mut j), get_varint(a, &mut j));
    if j != a.len() {
        return Err(Corrupt);
    }
    h.truncate(i);
    Ok(v)
}

// ---------------------------------------------------------------
// Counts and checksums
// ---------------------------------------------------------------

/// `n` counts as varints (`fts3EncodeIntArray`).
#[must_use]
pub fn encode_ints(v: &[u32]) -> AVec<u8> {
    let mut out = AVec::new();
    for x in v {
        put_varint(&mut out, i64::from(*x));
    }
    out
}

/// `n` counts from `a`, 0 past its end (`fts3DecodeIntArray`).
#[must_use]
pub fn decode_ints(a: &[u8], n: usize) -> AVec<u32> {
    let mut out: AVec<u32> = AVec::filled(0, n);
    let mut i = 0;
    if a.last().is_some_and(|b| b & 0x80 == 0) {
        for x in out.as_mut_slice() {
            if i >= a.len() {
                break;
            }
            *x = get_varint(a, &mut i) as u32;
        }
    }
    out
}

/// `fts3ChecksumEntry`: one position of one term.
#[must_use]
pub fn checksum(term: &[u8], langid: i32, index: usize, docid: i64, col: i64, pos: i64) -> u64 {
    let nine = |r: u64, v: i64| r.wrapping_mul(9).wrapping_add(v as u64);
    let mut r = nine(docid as u64, i64::from(langid));
    r = nine(r, index as i64);
    r = nine(r, col);
    r = nine(r, pos);
    term.iter().fold(r, |r, c| nine(r, i64::from(*c as i8)))
}

/// The checksum of a term's whole doclist (`fts3ChecksumIndex`).
///
/// # Errors
/// A malformed doclist.
pub fn checksum_doclist(term: &[u8], a: &[u8], langid: i32, index: usize, desc: bool) -> Res<u64> {
    let mut sum = 0;
    let mut r = Rows::new(a, desc)?;
    while !r.done {
        for p in super::doclist::decode_poslist(&a[r.list.0..r.list.1])?.iter() {
            sum ^= checksum(term, langid, index, r.id, p >> 32, p & 0xffff_ffff);
        }
        r.next(desc)?;
    }
    Ok(sum)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read a finished segment back through [`Seg`].
    fn read(blocks: &[(i64, AVec<u8>)], b: &Built) -> AVec<(AVec<u8>, AVec<u8>)> {
        let mut s = Seg::new(1, b.start, b.leaf_end, b.end, b.root.as_slice()).unwrap();
        let mut out = AVec::new();
        loop {
            while !s.step().unwrap() {
                let n = s.cur + 1;
                let d = blocks.iter().find(|x| x.0 == n).unwrap();
                s.feed(d.1.clone());
            }
            if s.eof {
                return out;
            }
            out.push((s.term.clone(), copy(s.doclist())));
        }
    }

    #[test]
    fn pending_terms_group_by_row_and_column() {
        let mut p = Pending::default();
        let n = p.add(b"b", 5, 0, 0) + p.add(b"b", 5, 0, 3) + p.add(b"b", 5, 2, 1);
        p.add(b"ab", 7, -1, 0);
        assert_eq!(n, 1 + ELEM + 6);
        let all = p.select(b"", true);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].0.as_slice(), b"ab");
        assert_eq!(all[0].1.as_slice(), &[7, 0]);
        assert_eq!(all[1].1.as_slice(), &[5, 2, 5, 1, 2, 3, 0]);
        assert_eq!(p.select(b"a", false).len(), 0);
        assert_eq!(p.select(b"a", true).len(), 1);
    }

    #[test]
    fn a_segment_reads_back_and_its_tree_finds_every_leaf() {
        let mut blocks = AVec::new();
        let mut want = AVec::new();
        for i in 0..500u32 {
            let t = alloc::format!("term{i:05}");
            let d = [i as u8 & 0x7f, 2, 0];
            want.push((copy(t.as_bytes()), copy(&d)));
        }
        let mut w = SegWriter::new(64, 10);
        for (t, d) in want.iter() {
            if let Some(b) = w.add(t.as_slice(), d.as_slice()).unwrap() {
                blocks.push(b);
            }
        }
        let (more, b) = w.finish();
        blocks.extend_from_slice(more.as_slice());
        assert_eq!(b.end, blocks.as_slice().last().unwrap().0);
        assert!(b.root.as_slice()[0] > 1);
        let got = read(blocks.as_slice(), &b);
        assert_eq!(got.len(), want.len());
        assert!(got == want);
        for (t, _) in want.iter() {
            let mut node = b.root.clone();
            let leaf = loop {
                let (c, last, h) = children(node.as_slice(), t.as_slice()).unwrap();
                assert!(c <= last);
                if h == 1 {
                    break c;
                }
                node = blocks.iter().find(|x| x.0 == c).unwrap().1.clone();
            };
            let mut s = Seg::new(1, leaf, leaf, b.end, b"").unwrap();
            assert!(!s.step().unwrap());
            s.feed(blocks.iter().find(|x| x.0 == leaf).unwrap().1.clone());
            loop {
                assert!(s.step().unwrap() && !s.eof);
                if s.term == *t {
                    break;
                }
            }
        }
    }

    #[test]
    fn merging_keeps_the_newest_list_of_a_row() {
        let new: &[u8] = &[1, 0, 2, 4, 0];
        let old: &[u8] = &[1, 2, 0, 1, 3, 0];
        assert_eq!(
            merge(&[new, old], false, false).unwrap().as_slice(),
            &[1, 0, 1, 3, 0, 1, 4, 0]
        );
        assert_eq!(
            merge(&[new, old], false, true).unwrap().as_slice(),
            &[2, 3, 0, 1, 4, 0]
        );
        let r = reverse(old).unwrap();
        assert_eq!(r.as_slice(), &[2, 3, 0, 1, 2, 0]);
        assert_eq!(merge(&[&[1, 0x82]], false, false), Err(Corrupt));
    }

    #[test]
    fn truncating_a_leaf_keeps_the_terms_from_the_key_on() {
        let mut w = SegWriter::new(1000, 1);
        for t in ["aa", "ab", "b"] {
            w.add(t.as_bytes(), &[1, 0]).unwrap();
        }
        let (_, b) = w.finish();
        let (t, child) = truncate(b.root.as_slice(), b"ab").unwrap();
        assert_eq!(child, 0);
        assert_eq!(
            t.as_slice(),
            &[0, 2, b'a', b'b', 2, 1, 0, 0, 1, b'b', 2, 1, 0]
        );
    }

    #[test]
    fn end_blocks_and_hints() {
        assert_eq!(end_block(b"12 -340"), (12, -340));
        assert_eq!(end_block(b"7"), (7, 0));
        let mut h = AVec::new();
        for v in [3, 9, 1024, 200] {
            put_varint(&mut h, v);
        }
        assert_eq!(hint_pop(&mut h), Ok((1024, 200)));
        assert_eq!(hint_pop(&mut h), Ok((3, 9)));
        assert_eq!(hint_pop(&mut h), Err(Corrupt));
        assert_eq!(
            decode_ints(encode_ints(&[1, 300]).as_slice(), 3).as_slice(),
            &[1, 300, 0]
        );
    }
}
