//! Keeping a B-tree balanced as `btree.c` does: `balance`,
//! `balance_deeper`, `balance_quick` and `balance_nonroot`, over page
//! images copied out of the cache (`Node`) and written back once done.
//!
//! The choices that decide the file's layout (which siblings take part,
//! how the cells are shared out, which page number each gets, the order
//! pages are allocated and freed in) are the pin's.

use super::node::{CellRef, Cells, LEAF, PageBuf, cell_len, copy_node, is_table};
use super::{copy_bytes, head};
use crate::arena::AVec;
use crate::error::{Error, Result};
use crate::pager::{Pager, be_u32, put_be_u32};
use crate::record::decode_varint;
use crate::storage::Storage;

/// The most siblings a balance takes in, and the most it leaves.
const NB: usize = 3;
const NEW: usize = NB + 2;

/// A page being changed: its image, and the cells that did not fit it
/// with their indexes, in order.
pub(super) struct Node {
    pub page: u32,
    pub d: AVec<u8>,
    pub ovfl: AVec<(usize, AVec<u8>)>,
    pub dirty: bool,
    pub usable: usize,
    pub secure: bool,
}

impl Node {
    /// Page `page`, checked to be a B-tree page.
    pub async fn load<S: Storage>(pager: &mut Pager<S>, page: u32) -> Result<Node, S::Error> {
        let node = Node::raw(pager, page).await?;
        head::<S::Error>(node.d.as_slice(), page)?;
        Ok(node)
    }

    /// Page `page` whatever it holds (a page just allocated).
    async fn raw<S: Storage>(pager: &mut Pager<S>, page: u32) -> Result<Node, S::Error> {
        let idx = pager.load(page).await?;
        Ok(Node {
            page,
            d: copy_bytes(pager.frame_data(idx)),
            ovfl: AVec::new(),
            dirty: false,
            usable: pager.usable() as usize,
            secure: pager.wipes(),
        })
    }

    /// A page allocated near `near` as an empty one of `kind`.
    async fn fresh<S: Storage>(
        pager: &mut Pager<S>,
        near: u32,
        kind: u8,
    ) -> Result<Node, S::Error> {
        let (page, _) = pager.alloc_page(near).await?;
        let mut n = Node::raw(pager, page).await?;
        n.buf().zero(kind);
        n.dirty = true;
        Ok(n)
    }

    // Size: one copy on a microcontroller, inlined on a host.
    #[cfg_attr(target_os = "none", inline(never))]
    pub fn buf(&mut self) -> PageBuf<'_> {
        PageBuf {
            hdr: if self.page == 1 { 100 } else { 0 },
            d: self.d.as_mut_slice(),
            usable: self.usable,
            secure: self.secure,
        }
    }

    pub async fn store<S: Storage>(&self, pager: &mut Pager<S>) -> Result<(), S::Error> {
        if self.dirty {
            let idx = pager.dirty_page(self.page).await?;
            pager.frame_data_mut(idx).copy_from_slice(self.d.as_slice());
        }
        Ok(())
    }

    /// Insert `cell` as cell `i`, or hold it over for the balance
    /// (`insertCell`).
    pub fn put(&mut self, i: usize, cell: AVec<u8>) -> Option<()> {
        let free = self.buf().free()?;
        if !self.ovfl.is_empty() || cell.len() + 2 > free {
            self.ovfl.push((i, cell));
            return Some(());
        }
        self.dirty = true;
        self.buf().insert(i, cell.as_slice(), free)
    }

    /// Remove cell `i`.
    pub fn remove(&mut self, i: usize) -> Option<()> {
        self.dirty = true;
        self.buf().remove(i)
    }

    /// Whether `balance` has work here: a cell held over, or more than
    /// two thirds of the page free.
    fn uneven(&mut self) -> Option<bool> {
        Some(!self.ovfl.is_empty() || self.buf().free()? * 3 > self.usable * 2)
    }
}

/// The way down to a page: each interior page and the child taken.
pub(super) type Path = AVec<(u32, usize)>;

/// Balance `node`, at depth `path.len()`, then its ancestors as far as
/// needed, and write them all (`balance`). `held` is an ancestor already
/// in hand, by its depth. The depth it stopped at is returned, with
/// `held` when that was below it.
pub(super) async fn balance<S: Storage>(
    pager: &mut Pager<S>,
    path: &mut Path,
    mut node: Node,
    mut held: Option<(usize, Node)>,
    bulk: bool,
) -> Result<Option<Node>, S::Error> {
    let corrupt = |page| Error::CorruptPage { page };
    let mut depth = path.len();
    while node.uneven().ok_or(corrupt(node.page.into()))? {
        let (mut parent, idx) = if depth == 0 {
            if node.ovfl.is_empty() {
                break;
            }
            // `balance_deeper`: the root's node moves to a new child.
            let kind = node.buf().kind();
            let mut child = Node::fresh(pager, node.page, kind).await?;
            copy_node(&node.buf(), &mut child.buf()).ok_or(corrupt(node.page.into()))?;
            child.ovfl = core::mem::take(&mut node.ovfl);
            node.dirty = true;
            node.buf().zero(kind & !LEAF);
            node.buf().set_right(child.page);
            path.clear();
            path.push((node.page, 0));
            depth = 1;
            (core::mem::replace(&mut node, child), 0)
        } else {
            let (page, idx) = path.as_slice()[depth - 1];
            match held.take() {
                Some((d, n)) if d == depth - 1 => (n, idx),
                h => {
                    held = h;
                    (Node::load(pager, page).await?, idx)
                }
            }
        };
        if !quick(pager, &mut parent, idx, &mut node).await? {
            spread(pager, &mut parent, idx, node, depth == 1, bulk).await?;
        }
        node = parent;
        depth -= 1;
    }
    node.store(pager).await?;
    Ok(held.map(|(_, n)| n))
}

/// `balance_quick`: a row appended to the last leaf of its parent goes
/// alone onto a new page. `false` when that is not what `node` holds.
async fn quick<S: Storage>(
    pager: &mut Pager<S>,
    parent: &mut Node,
    idx: usize,
    node: &mut Node,
) -> Result<bool, S::Error> {
    let corrupt = Error::CorruptPage {
        page: node.page.into(),
    };
    let n = node.buf().ncell();
    let kind = node.buf().kind();
    if !(is_table(kind)
        && kind & LEAF != 0
        && node.ovfl.len() == 1
        && node.ovfl.as_slice()[0].0 == n
        && parent.page != 1
        && parent.buf().ncell() == idx)
    {
        return Ok(false);
    }
    let Some((at, _)) = n.checked_sub(1).and_then(|i| node.buf().cell(i)) else {
        return Err(corrupt);
    };
    let mut div = AVec::new();
    div.extend_from_slice(&node.page.to_be_bytes());
    row_key(&node.d.as_slice()[at..], &mut div).ok_or(corrupt)?;
    let mut new = Node::fresh(pager, 0, kind).await?;
    let Some((_, cell)) = node.ovfl.pop() else {
        return Err(Error::CorruptPage {
            page: node.page.into(),
        });
    };
    new.put(0, cell)
        .and_then(|()| parent.put(idx, div))
        .ok_or(Error::CorruptPage {
            page: parent.page.into(),
        })?;
    parent.dirty = true;
    parent.buf().set_right(new.page);
    new.store(pager).await?;
    node.store(pager).await?;
    Ok(true)
}

/// Append the rowid varint of the table leaf cell `c` to `out`.
fn row_key(c: &[u8], out: &mut AVec<u8>) -> Option<()> {
    let k = decode_varint::<()>(c).ok()?.1;
    let c = c.get(k..)?;
    let n = decode_varint::<()>(c).ok()?.1;
    out.extend_from_slice(c.get(..n)?);
    Some(())
}

/// How a balance shares the cells out: page `i` gets those before
/// `cnt[i]`, and the pages below `k` are used.
struct Plan {
    cnt: [usize; NEW],
    k: usize,
}

/// The pin's packing: fill the pages from the left, then move cells right
/// while that evens a pair out (never for a `bulk` load). `ends` is where
/// each old page's cells end, `used` the bytes in use on it.
fn plan(
    cells: &Cells,
    ends: &[usize],
    used: &[usize],
    space: usize,
    leaf_data: bool,
    bulk: bool,
) -> Option<Plan> {
    let refs = cells.refs.as_slice();
    let total = refs.len();
    let size = |i: usize| refs.get(i).map(|r| r.len + 2);
    // Signed: a size may dip below zero while a divider is counted.
    let int = |n: usize| n as isize;
    // What cell `i` adds to the page after it: a divider leaves its page
    // and the next cell takes its place, except between table leaves.
    let next = |i: usize| {
        if i < total { size(i) } else { Some(0) }
    };
    let space = int(space);
    let mut cnt = [0usize; NEW];
    let mut sz = [0isize; NEW + 1];
    for (i, (e, u)) in ends.iter().zip(used).enumerate() {
        cnt[i] = *e;
        sz[i] = int(*u);
    }
    let mut k = ends.len();
    let mut i = 0;
    while i < k {
        while sz[i] > space {
            if i + 1 >= k {
                k = i + 2;
                if k > NEW {
                    return None;
                }
                sz[k - 1] = 0;
                cnt[k - 1] = total;
            }
            let last = cnt[i].checked_sub(1)?;
            let s = size(last)?;
            sz[i] -= int(s);
            sz[i + 1] += int(if leaf_data { s } else { next(cnt[i])? });
            cnt[i] = last;
        }
        while cnt[i] < total {
            let s = size(cnt[i])?;
            if sz[i] + int(s) > space {
                break;
            }
            sz[i] += int(s);
            cnt[i] += 1;
            sz[i + 1] -= int(if leaf_data { s } else { next(cnt[i])? });
        }
        if cnt[i] >= total {
            k = i + 1;
        } else if cnt[i] <= (if i > 0 { cnt[i - 1] } else { 0 }) {
            return None;
        }
        i += 1;
    }
    for i in (1..k).rev() {
        let (mut right, mut left) = (sz[i], sz[i - 1]);
        while let Some(r) = cnt[i - 1].checked_sub(1) {
            let s_r = int(size(r)?);
            let s_d = int(if leaf_data { size(r)? } else { size(r + 1)? });
            // (`szR + 2` against the pin's `szR + (last ? 0 : 2)`.)
            let gain = s_r - if i == k - 1 { 2 } else { 0 };
            if right != 0 && (bulk || right + s_d > left - gain) {
                break;
            }
            right += s_d;
            left -= s_r;
            cnt[i - 1] = r;
        }
        sz[i] = right;
        sz[i - 1] = left;
        if cnt[i - 1] <= (if i > 1 { cnt[i - 2] } else { 0 }) {
            return None;
        }
    }
    Some(Plan { cnt, k })
}

/// `balance_nonroot`: share the cells of child `idx` of `parent` (`node`)
/// and up to two of its siblings out over as few pages as hold them,
/// writing those pages; `parent` gets the new dividers, held over when
/// they do not fit it.
async fn spread<S: Storage>(
    pager: &mut Pager<S>,
    parent: &mut Node,
    idx: usize,
    mut node: Node,
    is_root: bool,
    bulk: bool,
) -> Result<(), S::Error> {
    let bad = |page| Error::CorruptPage { page };
    let up = parent.page;
    let usable = node.usable;
    let kind = node.buf().kind();
    let leaf = kind & LEAF != 0;
    let leaf_data = leaf && is_table(kind);
    if parent.buf().kind() != kind & !LEAF {
        return Err(bad(up.into()));
    }

    // ---- which children, and the dividers between them ----
    // `parent` holds at most one cell over, the one at `idx`.
    let over = parent.ovfl.len();
    let n = over + parent.buf().ncell();
    let (first, nold) = if n < 2 {
        (0, n + 1)
    } else {
        let first = if idx == 0 {
            0
        } else if idx == n {
            n - 2 + usize::from(bulk)
        } else {
            idx - 1
        };
        (first, if bulk { 2 } else { 3 })
    };
    let last = first + nold - 1;
    // Where the last child's number is in `parent`: the bytes stay put
    // while the dividers before it go.
    let right_at = if last == n {
        parent.buf().hdr + 8
    } else {
        parent.buf().cell(last - over).ok_or(bad(up.into()))?.0
    };
    parent.dirty = true;
    let mut pages = [0u32; NEW];
    pages[nold - 1] = child_at(parent, right_at).ok_or(bad(up.into()))?;
    let mut divs: [AVec<u8>; NB] = Default::default();
    for i in (0..nold - 1).rev() {
        let at = first + i;
        divs[i] = match parent.ovfl.as_slice().last() {
            Some((o, _)) if *o == at => match parent.ovfl.pop() {
                Some((_, c)) => c,
                None => return Err(bad(up.into())),
            },
            _ => {
                let at = at.checked_sub(parent.ovfl.len()).ok_or(bad(up.into()))?;
                let (off, len) = parent.buf().cell(at).ok_or(bad(up.into()))?;
                let c = copy_bytes(&parent.d.as_slice()[off..off + len]);
                parent.remove(at).ok_or(bad(up.into()))?;
                c
            }
        };
        pages[i] = be_u32(divs[i].as_slice(), 0);
    }
    if !parent.ovfl.is_empty() {
        return Err(bad(up.into()));
    }

    // ---- every cell, in order ----
    let mut cells = Cells {
        bufs: AVec::with_capacity(nold + 1),
        refs: AVec::new(),
    };
    let mut extra = AVec::new(); // the dividers and held-over cells
    let mut nodes: AVec<Node> = AVec::with_capacity(NEW);
    let mut old_end = [0usize; NEW];
    let mut used = [0usize; NB];
    let me = pages[..nold]
        .iter()
        .position(|p| *p == node.page)
        .ok_or(bad(up.into()))?;
    let mut node = Some(node);
    for i in 0..nold {
        let page = pages[i];
        if page == up || pages[..i].contains(&page) {
            return Err(bad(page.into()));
        }
        let mut old = match node.take() {
            Some(n) if i == me => n,
            n => {
                node = n;
                Node::load(pager, page).await?
            }
        };
        if gather(&mut old, i, kind, &mut cells.refs, &mut extra, nold).is_none() {
            return Err(bad(page.into()));
        }
        old_end[i] = cells.refs.len();
        let free = old.buf().free().ok_or(bad(page.into()))?;
        let start = old.buf().ptrs();
        let held: usize = old.ovfl.iter().map(|(_, c)| c.len() + 2).sum();
        used[i] = usable - start - free + held;
        if i + 1 < nold && !leaf_data {
            // The divider joins them: without its child pointer among
            // leaves, with the page's right child among interior pages.
            let skip = if leaf { 4 } else { 0 };
            let at = extra.len();
            extra.extend_from_slice(divs[i].as_slice().get(skip..).ok_or(bad(up.into()))?);
            while extra.len() - at < 4 {
                extra.push(0);
            }
            if !leaf {
                put_be_u32(extra.as_mut_slice(), at, old.buf().right());
            }
            cells.refs.push(CellRef {
                src: nold,
                at,
                len: extra.len() - at,
            });
        }
        cells.bufs.push(copy_bytes(old.d.as_slice()));
        nodes.push(old);
    }
    cells.bufs.push(extra);
    let total = cells.refs.len();
    old_end[nold..].fill(total);

    // ---- how many go on each page ----
    let space = usable - if leaf { 8 } else { 12 };
    let Plan { cnt, k } = plan(
        &cells,
        &old_end[..nold],
        &used[..nold],
        space,
        leaf_data,
        bulk,
    )
    .ok_or(bad(up.into()))?;

    // ---- the pages, the lowest numbers first ----
    let mut near = pages[0];
    for _ in nold..k {
        let new = Node::fresh(pager, if bulk { 1 } else { near }, kind).await?;
        near = new.page;
        nodes.push(new);
    }
    let mut gone = AVec::new();
    while nodes.len() > k {
        if let Some(n) = nodes.pop() {
            gone.push(n);
        }
    }
    let list = nodes.as_mut_slice();
    for i in 0..k {
        for j in i + 1..k {
            if list[j].page < list[i].page {
                let p = list[i].page;
                list[i].page = list[j].page;
                list[j].page = p;
            }
        }
    }
    parent
        .d
        .as_mut_slice()
        .get_mut(right_at..right_at + 4)
        .ok_or(bad(up.into()))?
        .copy_from_slice(&list[k - 1].page.to_be_bytes());
    if !leaf && nold != k {
        // The last page keeps the last old page's right child.
        let last_old = be_u32(cells.bufs.as_slice()[nold - 1].as_slice(), 8);
        list[k - 1].buf().set_right(last_old);
    }

    // ---- the new dividers ----
    let gap = usize::from(!leaf_data);
    for i in 0..k - 1 {
        let mut div = AVec::new();
        div.extend_from_slice(&list[i].page.to_be_bytes());
        let done = if leaf_data {
            cells.get(cnt[i] - 1).and_then(|c| row_key(c, &mut div))
        } else {
            cells.get(cnt[i]).and_then(|c| {
                if leaf {
                    div.extend_from_slice(c);
                    // A leaf cell of 4 bytes may be a padded shorter one.
                    let len = cell_len(kind & !LEAF, usable, div.as_slice())?;
                    div.truncate(len);
                } else {
                    list[i].buf().set_right(be_u32(c, 0));
                    div.extend_from_slice(c.get(4..)?);
                }
                Some(())
            })
        };
        done.and_then(|()| parent.put(first + i, div))
            .ok_or(bad(up.into()))?;
    }

    // ---- the pages themselves ----
    for i in 0..k {
        let n = &mut list[i];
        let (old, new) = if i == 0 {
            (0, 0)
        } else {
            (
                if i < nold {
                    old_end[i - 1] + gap
                } else {
                    total
                },
                cnt[i - 1] + gap,
            )
        };
        let ovfl = core::mem::take(&mut n.ovfl);
        let mut over = [0usize; NB + 1];
        let over = over.get_mut(..ovfl.len()).ok_or(bad(n.page.into()))?;
        for (o, (at, _)) in over.iter_mut().zip(ovfl.iter()) {
            *o = *at;
        }
        n.dirty = true;
        cnt[i]
            .checked_sub(new)
            .and_then(|len| n.buf().edit(&cells, i, old, new, len, over))
            .ok_or(bad(n.page.into()))?;
    }

    // ---- a root left with one child takes its place ----
    let free = list[0].buf().free().ok_or(bad(up.into()))?;
    let mut shrunk = false;
    if is_root && parent.buf().ncell() == 0 && parent.ovfl.is_empty() && parent.buf().hdr <= free {
        list[0]
            .buf()
            .defragment(None, free)
            .and_then(|()| copy_node(&list[0].buf(), &mut parent.buf()))
            .ok_or(bad(up.into()))?;
        shrunk = true;
    }
    for n in nodes.iter() {
        n.store(pager).await?;
    }
    if shrunk {
        pager.free_page(nodes.as_slice()[0].page).await?;
    }
    while let Some(n) = gone.pop() {
        n.store(pager).await?;
        pager.free_page(n.page).await?;
    }
    Ok(())
}

/// The page number at `at` in `n`.
fn child_at(n: &Node, at: usize) -> Option<u32> {
    Some(be_u32(n.d.as_slice().get(at..at + 4)?, 0))
}

/// List old sibling `i`'s cells in `refs`, those held over (copied to
/// `extra`, buffer `spare`) in their places.
fn gather(
    old: &mut Node,
    i: usize,
    kind: u8,
    refs: &mut AVec<CellRef>,
    extra: &mut AVec<u8>,
    spare: usize,
) -> Option<()> {
    let n = old.buf().ncell();
    if old.buf().kind() != kind {
        return None;
    }
    let from = old.ovfl.as_slice().first().map_or(n, |(o, _)| *o);
    for j in 0..=n {
        if j == from {
            for (_, c) in old.ovfl.iter() {
                refs.push(CellRef {
                    src: spare,
                    at: extra.len(),
                    len: c.len(),
                });
                extra.extend_from_slice(c.as_slice());
            }
        }
        if j < n {
            let (at, len) = old.buf().cell(j)?;
            refs.push(CellRef { src: i, at, len });
        }
    }
    Some(())
}
