//! B-tree layer (SPEC §5.4): page and cell codec, cursors and seeks.
//! Writing is in the submodules, ports of the pin's `btree.c` that give a
//! file the bytes the pin gives it: `node` edits one page in place,
//! `balance` shares cells out over sibling pages, `edit` inserts and
//! deletes.

use crate::arena::AVec;
use crate::error::{Error, Result, SchemaKind};
use crate::pager::{Pager, be_u16, be_u32, put_be_u32};
use crate::record::{decode_varint, encode_varint};
use crate::storage::Storage;

#[cfg(feature = "indexes")]
use crate::record::{KeyOrder, compare_coll, compare_coll_in};
#[cfg(feature = "indexes")]
use crate::record::{OwnedValue, Value, decode_record_into};

mod balance;
mod edit;
#[cfg(feature = "indexes")]
mod load;
mod node;
pub use edit::*;
#[cfg(feature = "indexes")]
pub(crate) use load::Sorter;

/// Deeper than any B-tree the format allows (the pin's
/// `BTCURSOR_MAX_DEPTH`): a cycle.
const MAX_DEPTH: usize = 20;

pub const KIND_INTERIOR_INDEX: u8 = 0x02;
pub const KIND_INTERIOR_TABLE: u8 = 0x05;
pub const KIND_LEAF_INDEX: u8 = 0x0A;
pub const KIND_LEAF_TABLE: u8 = 0x0D;

#[derive(Debug, Clone, Copy)]
pub struct PageHead {
    pub kind: u8,
    pub first_freeblock: u16,
    pub ncell: u16,
    /// Absolute offset where cell content begins (65536 for 0).
    pub content_start: usize,
    pub frag: u8,
    pub rightmost: u32,
    pub hdr_off: usize,
    pub hdr_len: usize,
}

impl PageHead {
    pub fn is_leaf(&self) -> bool {
        self.kind == KIND_LEAF_TABLE || self.kind == KIND_LEAF_INDEX
    }
    pub fn cell_ptrs_off(&self) -> usize {
        self.hdr_off + self.hdr_len
    }
}

pub fn head<E>(bytes: &[u8], page: u32) -> Result<PageHead, E> {
    let hdr_off = if page == 1 { 100 } else { 0 };
    if bytes.len() < hdr_off + 8 {
        return Err(Error::CorruptPage { page });
    }
    let kind = bytes[hdr_off];
    if !matches!(
        kind,
        KIND_INTERIOR_INDEX | KIND_INTERIOR_TABLE | KIND_LEAF_INDEX | KIND_LEAF_TABLE
    ) {
        return Err(Error::CorruptPage { page });
    }
    let leaf = kind == KIND_LEAF_TABLE || kind == KIND_LEAF_INDEX;
    let hdr_len = if leaf { 8 } else { 12 };
    if bytes.len() < hdr_off + hdr_len {
        return Err(Error::CorruptPage { page });
    }
    let cs = be_u16(bytes, hdr_off + 5);
    let content_start = if cs == 0 { 65536 } else { usize::from(cs) };
    Ok(PageHead {
        kind,
        first_freeblock: be_u16(bytes, hdr_off + 1),
        ncell: be_u16(bytes, hdr_off + 3),
        content_start,
        frag: bytes[hdr_off + 7],
        rightmost: if leaf { 0 } else { be_u32(bytes, hdr_off + 8) },
        hdr_off,
        hdr_len,
    })
}

pub(crate) fn cell_ptr<E>(bytes: &[u8], head: &PageHead, i: usize, page: u32) -> Result<usize, E> {
    let off = head.cell_ptrs_off() + 2 * i;
    if off + 2 > bytes.len() {
        return Err(Error::CorruptPage { page });
    }
    Ok(usize::from(be_u16(bytes, off)))
}

/// Local-payload byte count for a table leaf cell (SQFMT §1.6):
/// X = U-35; if P > X, K = M + ((P-M) mod (U-4)) with
/// M = ((U-12)*32/255)-23; keep K if K <= X else M.
pub fn table_leaf_local(usable: usize, payload_len: usize) -> usize {
    let x = usable - 35;
    if payload_len <= x {
        return payload_len;
    }
    let m = (usable - 12) * 32 / 255 - 23;
    let k = m + (payload_len - m) % (usable - 4);
    if k <= x { k } else { m }
}

/// Metadata for one leaf cell, pointing into a page snapshot the
/// cursor owns — the scan cache parses a page with O(1)
/// allocations instead of one image copy per cell (SPEC §4.1).
#[derive(Clone, Copy)]
pub struct CellMeta {
    /// Offset and length of the whole on-page cell image.
    pub cell_off: usize,
    pub cell_len: usize,
    pub rowid: i64,
    pub payload_len: usize,
    pub local_off: usize,
    pub local_len: usize,
    pub overflow: u32,
}

/// Parse the table leaf cell at `at`, which comes from the page's cell
/// pointers: untrusted.
#[inline]
fn cell_meta<E>(bytes: &[u8], at: usize, page: u32, usable: usize) -> Result<CellMeta, E> {
    let cell_bytes = bytes.get(at..).ok_or(Error::CorruptPage { page })?;
    let (plen, n1) = decode_varint::<E>(cell_bytes)?;
    let rest = cell_bytes.get(n1..).ok_or(Error::CorruptPage { page })?;
    let (rowid, n2) = decode_varint::<E>(rest)?;
    let plen = plen as usize;
    let local = table_leaf_local(usable, plen);
    let start = at + n1 + n2;
    let end = start
        .checked_add(local)
        .ok_or(Error::CorruptPage { page })?;
    if end > bytes.len() {
        return Err(Error::CorruptPage { page });
    }
    let mut overflow = 0u32;
    let mut cell_len = n1 + n2 + local;
    if plen > local {
        if end + 4 > bytes.len() {
            return Err(Error::CorruptPage { page });
        }
        overflow = be_u32(bytes, end);
        cell_len += 4;
    }
    Ok(CellMeta {
        cell_off: at,
        cell_len,
        rowid: rowid as i64,
        payload_len: plen,
        local_off: start,
        local_len: local,
        overflow,
    })
}

/// Table leaf page `bytes`' cell `i`.
#[cfg(any(feature = "write", feature = "sql"))]
fn leaf_cell_meta<E>(bytes: &[u8], page: u32, usable: usize, i: usize) -> Result<CellMeta, E> {
    let h = head::<E>(bytes, page)?;
    cell_meta(bytes, cell_ptr::<E>(bytes, &h, i, page)?, page, usable)
}

/// Parse a leaf page's cell metadata (no payload copies).
pub fn leaf_cells_meta<E>(bytes: &[u8], page: u32, usable: usize) -> Result<AVec<CellMeta>, E> {
    let h = head::<E>(bytes, page)?;
    if h.kind == KIND_LEAF_INDEX || h.kind == KIND_INTERIOR_INDEX {
        return Err(Error::Unsupported);
    }
    if h.kind != KIND_LEAF_TABLE {
        return Err(Error::CorruptPage { page });
    }
    // One allocation for the whole cell table instead of ~log2(ncell)
    // regrowths; capped at the pointers the page can hold, so a corrupt
    // `ncell` reserves no more than the loop could have pushed.
    let fits = bytes.len().saturating_sub(h.cell_ptrs_off()) / 2;
    let mut out = AVec::with_capacity(usize::from(h.ncell).min(fits));
    for i in 0..usize::from(h.ncell) {
        let at = cell_ptr::<E>(bytes, &h, i, page)?;
        out.push(cell_meta::<E>(bytes, at, page, usable)?);
    }
    Ok(out)
}

/// Parse an interior table page: (child, divider-key) pairs plus the
/// rightmost child. A pair's key is the largest rowid in that child's
/// subtree (SPEC §5.4).
pub fn interior_cells<E>(bytes: &[u8], page: u32) -> Result<(AVec<(u32, i64)>, u32), E> {
    let h = head::<E>(bytes, page)?;
    if h.kind == KIND_LEAF_INDEX || h.kind == KIND_INTERIOR_INDEX {
        return Err(Error::Unsupported);
    }
    if h.kind != KIND_INTERIOR_TABLE {
        return Err(Error::CorruptPage { page });
    }
    let mut out = AVec::new();
    for i in 0..usize::from(h.ncell) {
        let ptr = cell_ptr::<E>(bytes, &h, i, page)?;
        if ptr + 4 > bytes.len() {
            return Err(Error::CorruptPage { page });
        }
        let child = be_u32(bytes, ptr);
        let (key, _) = decode_varint::<E>(&bytes[ptr + 4..])?;
        out.push((child, key as i64));
    }
    Ok((out, h.rightmost))
}

fn content_code(content: usize) -> u16 {
    if content == 65536 { 0 } else { content as u16 }
}

fn copy_bytes(b: &[u8]) -> AVec<u8> {
    let mut a = AVec::with_capacity(b.len());
    a.extend_from_slice(b);
    a
}

// ----------------------------------------------------------------
// Reading
// ----------------------------------------------------------------

/// Reassemble a full payload from its local part + overflow chain.
pub async fn assemble_payload<S: Storage>(
    pager: &mut Pager<S>,
    local: &[u8],
    total_len: usize,
    first_overflow: u32,
) -> Result<AVec<u8>, S::Error> {
    let mut out = AVec::new();
    assemble_payload_into(pager, local, total_len, first_overflow, &mut out).await?;
    Ok(out)
}

/// `assemble_payload` into a caller-owned, reusable buffer (the
/// steady-state scan path; SPEC §4.1).
pub async fn assemble_payload_into<S: Storage>(
    pager: &mut Pager<S>,
    local: &[u8],
    total_len: usize,
    first_overflow: u32,
    out: &mut AVec<u8>,
) -> Result<(), S::Error> {
    out.clear();
    for b in local {
        out.push(*b);
    }
    let usable = pager.usable() as usize;
    let per_page = usable - 4;
    let mut next = first_overflow;
    let mut hops = 0u32;
    while out.len() < total_len {
        if next == 0 {
            return Err(Error::CorruptRecord);
        }
        hops += 1;
        if hops > pager.page_count() + 1 {
            return Err(Error::OverflowChainCycle);
        }
        let idx = pager.load(next).await?;
        let (following, chunk) = {
            let d = pager.frame_data(idx);
            if d.len() < 4 {
                return Err(Error::CorruptPage { page: next });
            }
            let following = be_u32(d, 0);
            let want = total_len - out.len();
            let take = want.min(per_page);
            if 4 + take > d.len() {
                return Err(Error::CorruptPage { page: next });
            }
            (following, copy_bytes(&d[4..4 + take]))
        };
        for b in chunk.iter() {
            out.push(*b);
        }
        next = following;
    }
    // A UTF-16 database's record reads as UTF-8 above this layer
    // (v0.16, `utf16`; `utf16::transcode_record`).
    #[cfg(feature = "utf16")]
    if let Some(be) = crate::utf16::byte_order(pager.text_enc()) {
        let raw = core::mem::take(out);
        crate::utf16::transcode_record::<S::Error>(raw.as_slice(), be, false, out)?;
    }
    Ok(())
}

/// The bytes a record is stored as (v0.16, `utf16`): None in a
/// UTF-8 database (the record itself), else its TEXT values in the
/// file's UTF-16.
#[cfg(feature = "utf16")]
fn stored_record<E>(enc: crate::record::TextEnc, rec: &[u8]) -> Result<Option<AVec<u8>>, E> {
    match crate::utf16::byte_order(enc) {
        None => Ok(None),
        Some(be) => {
            let mut out = AVec::new();
            crate::utf16::transcode_record::<E>(rec, be, true, &mut out)?;
            Ok(Some(out))
        }
    }
}

#[cfg_attr(feature = "vm", derive(Clone))]
enum ScanFrame {
    Unresolved { page: u32 },
    Interior { page: u32, next_child: usize },
    Leaf { page: u32, next_cell: usize },
}

/// A full-scan cursor over a table B-tree (SPEC §5.4). State lives
/// in the cursor (hence in its owning `Statement`), never in a
/// future, so it spans suspensions intact (§5.1.2).
#[cfg_attr(feature = "vm", derive(Clone))]
pub struct ScanCursor {
    stack: AVec<ScanFrame>,
    done: bool,
    /// Snapshot + cell-metadata cache for the leaf currently being
    /// yielded from: a page is loaded and parsed once, not once
    /// per row (SPEC §4.1's steady-state scan-loop gate).
    leaf_cache_page: u32,
    leaf_img: AVec<u8>,
    leaf_meta: AVec<CellMeta>,
    /// Rows below this rowid are skipped, interior pages descending
    /// straight to it (v0.16, `expr_index`: a rowid range scan);
    /// cleared once a row at or past it is reached.
    #[cfg(any(feature = "expr_index", feature = "fts4"))]
    min: Option<i64>,
    /// The table's root, and — once the first row is asked for and
    /// the root is a WITHOUT ROWID table's clustered tree (v0.16,
    /// `without_rowid`) — the cursor over that tree.
    #[cfg(feature = "without_rowid")]
    root: u32,
    #[cfg(feature = "without_rowid")]
    wr: Option<(usize, alloc::boxed::Box<IndexCursor>)>,
    #[cfg(feature = "without_rowid")]
    wr_checked: bool,
}

impl ScanCursor {
    pub fn new(root: u32) -> ScanCursor {
        let mut stack = AVec::new();
        stack.push(ScanFrame::Unresolved { page: root });
        ScanCursor {
            stack,
            done: false,
            leaf_cache_page: 0,
            leaf_img: AVec::new(),
            leaf_meta: AVec::new(),
            #[cfg(any(feature = "expr_index", feature = "fts4"))]
            min: None,
            #[cfg(feature = "without_rowid")]
            root,
            #[cfg(feature = "without_rowid")]
            wr: None,
            #[cfg(feature = "without_rowid")]
            wr_checked: false,
        }
    }

    /// A scan starting at the first row whose rowid is `min` or more
    /// (v0.16, `expr_index`).
    #[cfg(any(feature = "expr_index", feature = "fts4"))]
    pub fn from_rowid(root: u32, min: i64) -> ScanCursor {
        let mut c = ScanCursor::new(root);
        c.min = Some(min);
        c
    }

    /// Advance to the next row: (rowid, full payload).
    pub async fn next_row<S: Storage>(
        &mut self,
        pager: &mut Pager<S>,
    ) -> Result<Option<(i64, AVec<u8>)>, S::Error> {
        let mut buf = AVec::new();
        match self.next_row_into(pager, &mut buf).await? {
            Some(rowid) => Ok(Some((rowid, buf))),
            None => Ok(None),
        }
    }

    /// Advance to the next row, assembling its payload into the
    /// caller's reusable buffer; returns the rowid.
    pub async fn next_row_into<S: Storage>(
        &mut self,
        pager: &mut Pager<S>,
        buf: &mut AVec<u8>,
    ) -> Result<Option<i64>, S::Error> {
        if self.done {
            return Ok(None);
        }
        // A WITHOUT ROWID table (v0.16): its clustered tree in key
        // order, each row in the table's column order under a
        // handle standing in for the rowid.
        #[cfg(feature = "without_rowid")]
        {
            if !self.wr_checked {
                self.wr_checked = true;
                if let Some(t) = pager.wr.table_of(self.root) {
                    let cur = crate::wr::clustered_cursor(pager, t);
                    self.wr = Some((t, alloc::boxed::Box::new(cur)));
                }
            }
            if let Some((t, cur)) = self.wr.as_mut() {
                // The layouts may have been rebuilt since (a schema
                // change part-way through the statement).
                *t = pager.wr.table_of(self.root).ok_or(Error::Unsupported)?;
                let r = crate::wr::scan_next(pager, *t, cur, buf).await?;
                if r.is_none() {
                    self.done = true;
                }
                return Ok(r);
            }
        }
        let usable = pager.usable() as usize;
        loop {
            let (page, mode) = match self.stack.as_slice().last() {
                Some(ScanFrame::Unresolved { page }) => (*page, 0),
                Some(ScanFrame::Interior { page, .. }) => (*page, 1),
                Some(ScanFrame::Leaf { page, .. }) => (*page, 2),
                None => {
                    self.done = true;
                    return Ok(None);
                }
            };
            let idx = pager.load(page).await?;
            // Read the header straight from the frame: parsing
            // completes before any further pager call that could
            // evict it, and parsed cells are cursor-owned clones.
            let h = head::<S::Error>(pager.frame_data(idx), page)?;
            if mode == 0 {
                // Classify and replace the unresolved frame.
                self.stack.pop();
                if h.is_leaf() {
                    if h.kind != KIND_LEAF_TABLE {
                        return Err(Error::Unsupported);
                    }
                    self.stack.push(ScanFrame::Leaf { page, next_cell: 0 });
                } else {
                    self.stack.push(ScanFrame::Interior {
                        page,
                        next_child: 0,
                    });
                }
                continue;
            }
            if mode == 2 {
                let ci = match self.stack.as_slice().last() {
                    Some(ScanFrame::Leaf { next_cell, .. }) => *next_cell,
                    _ => unreachable!(),
                };
                if ci >= usize::from(h.ncell) {
                    self.stack.pop();
                    continue;
                }
                if self.leaf_cache_page != page {
                    // Snapshot for the parse: assemble calls below
                    // may evict this frame mid-parse otherwise.
                    self.leaf_img = copy_bytes(pager.frame_data(idx));
                    self.leaf_meta =
                        leaf_cells_meta::<S::Error>(self.leaf_img.as_slice(), page, usable)?;
                    self.leaf_cache_page = page;
                }
                let cell = self.leaf_meta.as_slice()[ci];
                let (rowid, plen, ovf) = (cell.rowid, cell.payload_len, cell.overflow);
                #[cfg(any(feature = "expr_index", feature = "fts4"))]
                if let Some(m) = self.min {
                    if rowid < m {
                        if let Some(ScanFrame::Leaf { next_cell, .. }) =
                            self.stack.as_mut_slice().last_mut()
                        {
                            *next_cell = ci + 1;
                        }
                        continue;
                    }
                    self.min = None;
                }
                let local =
                    &self.leaf_img.as_slice()[cell.local_off..cell.local_off + cell.local_len];
                // Checkpoint progress BEFORE the payload awaits
                // (SPEC §5.1.1): a dropped future re-produces this
                // row rather than skipping it — the executor only
                // advances its own copy after a completed step.
                assemble_payload_into(pager, local, plen, ovf, buf).await?;
                if let Some(ScanFrame::Leaf { next_cell, .. }) =
                    self.stack.as_mut_slice().last_mut()
                {
                    *next_cell = ci + 1;
                }
                return Ok(Some(rowid));
            }
            // Interior: descend into the next child.
            let ci = match self.stack.as_slice().last() {
                Some(ScanFrame::Interior { next_child, .. }) => *next_child,
                _ => unreachable!(),
            };
            let (pairs, rightmost) = interior_cells::<S::Error>(pager.frame_data(idx), page)?;
            // A rowid range scan's first descent (v0.16): straight to
            // the child that may hold its first row.
            #[cfg(any(feature = "expr_index", feature = "fts4"))]
            let ci = match self.min {
                Some(m) if ci == 0 => pairs
                    .iter()
                    .position(|(_, k)| *k >= m)
                    .unwrap_or(pairs.len()),
                _ => ci,
            };
            if ci > pairs.len() {
                self.stack.pop();
                continue;
            }
            let child = if ci < pairs.len() {
                pairs.as_slice()[ci].0
            } else {
                rightmost
            };
            if let Some(ScanFrame::Interior { next_child, .. }) =
                self.stack.as_mut_slice().last_mut()
            {
                *next_child = ci + 1;
            }
            self.stack.push(ScanFrame::Unresolved { page: child });
        }
    }
}

/// The rowid of table page cell `i`.
fn cell_rowid<E>(d: &[u8], h: &PageHead, i: usize, page: u32) -> Result<i64, E> {
    let mut at = cell_ptr::<E>(d, h, i, page)?;
    at += if h.is_leaf() {
        decode_varint::<E>(d.get(at..).ok_or(Error::CorruptPage { page })?)?.1
    } else {
        4
    };
    let c = d.get(at..).ok_or(Error::CorruptPage { page })?;
    Ok(decode_varint::<E>(c)?.0 as i64)
}

/// Interior page child `i` (`ncell` is the rightmost).
fn child_of<E>(d: &[u8], h: &PageHead, i: usize, page: u32) -> Result<u32, E> {
    if i >= usize::from(h.ncell) {
        return Ok(h.rightmost);
    }
    let at = cell_ptr::<E>(d, h, i, page)?;
    let c = d.get(at..at + 4).ok_or(Error::CorruptPage { page })?;
    Ok(be_u32(c, 0))
}

/// Find row `rowid` of the table rooted at `root` by binary search: its
/// leaf, the first cell there not below it, and whether that is the row.
/// `path` gets the way down.
async fn find_row<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    rowid: i64,
    mut path: Option<&mut AVec<(u32, usize)>>,
) -> Result<(u32, usize, bool), S::Error> {
    let mut page = root;
    for _ in 0..=MAX_DEPTH {
        let idx = pager.load(page).await?;
        let d = pager.frame_data(idx);
        let h = head::<S::Error>(d, page)?;
        if h.kind != KIND_LEAF_TABLE && h.kind != KIND_INTERIOR_TABLE {
            return Err(Error::Unsupported);
        }
        let n = usize::from(h.ncell);
        let (mut lo, mut hi, mut hit) = (0, n, false);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let k = cell_rowid::<S::Error>(d, &h, mid, page)?;
            if k < rowid {
                lo = mid + 1;
            } else {
                hi = mid;
                hit = k == rowid;
            }
        }
        if h.is_leaf() {
            return Ok((page, lo, hit));
        }
        let child = child_of::<S::Error>(d, &h, lo, page)?;
        if let Some(p) = path.as_mut() {
            p.push((page, lo));
        }
        page = child;
    }
    Err(Error::CorruptPage { page })
}

/// A rowid table's rows from the largest rowid down (v0.17,
/// `expr_index`): a reversed rowid range, read a row at a time.
#[cfg(feature = "expr_index")]
pub struct BackCursor {
    /// The interior pages above `page`, and the child taken in each.
    path: AVec<(u32, usize)>,
    page: u32,
    /// The leaf's cells still to come: those before this one.
    pos: usize,
}

#[cfg(feature = "expr_index")]
impl BackCursor {
    /// Starts at the last row whose rowid is `max` or less.
    pub async fn new<S: Storage>(
        pager: &mut Pager<S>,
        root: u32,
        max: i64,
    ) -> Result<BackCursor, S::Error> {
        let mut path = AVec::new();
        let (page, pos, hit) = find_row(pager, root, max, Some(&mut path)).await?;
        Ok(BackCursor {
            path,
            page,
            pos: pos + usize::from(hit),
        })
    }

    /// The next row down: its rowid, its payload in `buf`.
    pub async fn next_row_into<S: Storage>(
        &mut self,
        pager: &mut Pager<S>,
        buf: &mut AVec<u8>,
    ) -> Result<Option<i64>, S::Error> {
        while self.pos == 0 {
            // The nearest page above with a child further left, then
            // down that child's right edge.
            let Some((above, at)) = self.path.pop() else {
                return Ok(None);
            };
            let Some(at) = at.checked_sub(1) else {
                continue;
            };
            let (mut page, mut at) = (above, at);
            loop {
                let idx = pager.load(page).await?;
                let d = pager.frame_data(idx);
                let h = head::<S::Error>(d, page)?;
                let n = usize::from(h.ncell);
                if h.kind == KIND_LEAF_TABLE {
                    self.page = page;
                    self.pos = n;
                    break;
                }
                if h.kind != KIND_INTERIOR_TABLE || self.path.len() > MAX_DEPTH {
                    return Err(Error::CorruptPage { page });
                }
                let i = at.min(n);
                self.path.push((page, i));
                page = child_of::<S::Error>(d, &h, i, page)?;
                at = usize::MAX;
            }
        }
        let page = self.page;
        let usable = pager.usable() as usize;
        let idx = pager.load(page).await?;
        let d = pager.frame_data(idx);
        let h = head::<S::Error>(d, page)?;
        let at = cell_ptr::<S::Error>(d, &h, self.pos - 1, page)?;
        let m = cell_meta::<S::Error>(d, at, page, usable)?;
        let local = copy_bytes(&d[m.local_off..m.local_off + m.local_len]);
        assemble_payload_into(pager, local.as_slice(), m.payload_len, m.overflow, buf).await?;
        self.pos -= 1;
        Ok(Some(m.rowid))
    }
}

/// Largest rowid in the table rooted at `root`, if any.
pub async fn seek_max_rowid<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
) -> Result<Option<i64>, S::Error> {
    // A WITHOUT ROWID table has no rowids (v0.16): its rows take
    // fresh handles (`new_rowid`).
    #[cfg(feature = "without_rowid")]
    if pager.wr.table_of(root).is_some() {
        return Ok(None);
    }
    let mut page = root;
    for _ in 0..=MAX_DEPTH {
        let idx = pager.load(page).await?;
        let d = pager.frame_data(idx);
        let h = head::<S::Error>(d, page)?;
        if h.kind == KIND_LEAF_TABLE {
            return match usize::from(h.ncell).checked_sub(1) {
                Some(i) => Ok(Some(cell_rowid::<S::Error>(d, &h, i, page)?)),
                None => Ok(None),
            };
        }
        if h.kind != KIND_INTERIOR_TABLE {
            return Err(Error::Unsupported);
        }
        page = h.rightmost;
    }
    Err(Error::CorruptPage { page })
}

/// Find one row by rowid.
pub async fn seek_rowid<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    rowid: i64,
) -> Result<Option<AVec<u8>>, S::Error> {
    // A WITHOUT ROWID table (v0.16): the row the handle names.
    #[cfg(feature = "without_rowid")]
    if let Some(t) = pager.wr.table_of(root) {
        return crate::wr::seek(pager, t, rowid).await;
    }
    let (page, pos, hit) = find_row(pager, root, rowid, None).await?;
    if !hit {
        return Ok(None);
    }
    let usable = pager.usable() as usize;
    let idx = pager.load(page).await?;
    let d = pager.frame_data(idx);
    let h = head::<S::Error>(d, page)?;
    let m = cell_meta::<S::Error>(d, cell_ptr::<S::Error>(d, &h, pos, page)?, page, usable)?;
    let local = copy_bytes(&d[m.local_off..m.local_off + m.local_len]);
    Ok(Some(
        assemble_payload(pager, local.as_slice(), m.payload_len, m.overflow).await?,
    ))
}

/// The rowid a new row without an explicit one takes in the table
/// rooted at `root` (v0.16, `sql`): one past the largest, 1 for an
/// empty table, and when the largest is 9223372036854775807 the
/// smallest unused positive rowid — the pin picks a random unused
/// one, and any unused rowid serves (v0.16 review fix: ANALYZE and
/// INSERT failed there). `DatabaseFull` when every positive rowid
/// is taken. Without `sql` such an insert fails.
#[cfg(feature = "sql")]
pub async fn new_rowid<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<i64, S::Error> {
    // A WITHOUT ROWID table's new row (v0.16): a fresh handle.
    #[cfg(feature = "without_rowid")]
    if pager.wr.table_of(root).is_some() {
        return Ok(pager.wr.fresh(root));
    }
    let max = seek_max_rowid(pager, root).await?;
    if let Some(n) = max.map_or(Some(1), |m| m.checked_add(1)) {
        return Ok(n);
    }
    let mut cur = ScanCursor::new(root);
    let mut buf = AVec::new();
    let mut want = 1i64;
    while let Some(id) = cur.next_row_into(pager, &mut buf).await? {
        if id > want {
            break;
        }
        if id == want {
            want = want.checked_add(1).ok_or(Error::Schema {
                kind: SchemaKind::DatabaseFull,
            })?;
        }
    }
    Ok(want)
}

// ----------------------------------------------------------------
// Index B-trees (v0.3, SPEC §2/§5.4) — feature `indexes`.
//
// An index key is a record of the indexed columns followed by the
// rowid (SQFMT §2.1/§2.6, verified against the pinned oracle).
// Index B-trees are true B-trees, not B+-trees: a key stored in an
// interior page is a real entry and appears nowhere else (also
// oracle-verified: after splits, the promoted key is absent from
// both leaves). Interior cell = u32 child + key payload; the child
// holds keys strictly below the cell's key. Overflow uses the
// index thresholds of SQFMT §1.6.
// ----------------------------------------------------------------

/// X of SQFMT §1.6 for an index cell: the largest payload kept
/// wholly on its page, ((U-12)*64/255)-23.
fn index_max_local(usable: usize) -> usize {
    (usable - 12) * 64 / 255 - 23
}

/// Local-payload byte count for an index cell (SQFMT §1.6):
/// X = ((U-12)*64/255)-23; if P > X, M = ((U-12)*32/255)-23 and
/// K = M + ((P-M) mod (U-4)); keep K if K <= X else M.
pub fn index_local(usable: usize, payload_len: usize) -> usize {
    let x = index_max_local(usable);
    if payload_len <= x {
        return payload_len;
    }
    let m = (usable - 12) * 32 / 255 - 23;
    let k = m + (payload_len - m) % (usable - 4);
    if k <= x { k } else { m }
}

/// A cell takes at least 4 bytes of its page, as on the pin (its
/// `fillInCell` pads a shorter one with zeros; v0.16: only a WITHOUT
/// ROWID table's records, with no rowid, are that short). `after` is
/// what follows the cell on its page, read for the padding bytes.
#[cfg(any(feature = "indexes", feature = "write"))]
#[inline(always)]
fn pad_cell(img: &mut AVec<u8>, after: &[u8]) {
    #[cfg(feature = "without_rowid")]
    {
        let mut k = 0usize;
        while img.len() < 4 {
            img.push(after.get(k).copied().unwrap_or(0));
            k += 1;
        }
    }
    let _ = (img, after);
}

/// One parsed index cell (leaf or interior).
#[cfg(any(feature = "indexes", feature = "write"))]
#[derive(Clone)]
pub struct IndexCell {
    /// Left child page (interior cells only; 0 in leaf cells).
    pub child: u32,
    /// The full on-page cell image (child prefix when interior,
    /// then varint payload length, local payload, overflow ptr).
    pub bytes: AVec<u8>,
    pub payload_len: usize,
    pub local_len: usize,
    pub overflow: u32,
    /// Offset of the local payload inside `bytes`.
    pub payload_off: usize,
}

#[cfg(any(feature = "indexes", feature = "write"))]
impl IndexCell {
    pub fn local_bytes(&self) -> &[u8] {
        &self.bytes.as_slice()[self.payload_off..self.payload_off + self.local_len]
    }
}

/// Where an index cell's parts sit on its page (everything
/// `parse_index_cell` reads from the cell, before copying it out).
#[cfg(any(feature = "indexes", feature = "write"))]
pub(crate) struct IndexCellLayout {
    child: u32,
    pub(crate) payload_len: usize,
    pub(crate) local_len: usize,
    pub(crate) overflow: u32,
    /// Offset of the local payload from the cell start.
    pub(crate) payload_off: usize,
    /// Cell length on the page, before the 4-byte minimum padding.
    total: usize,
}

#[cfg(any(feature = "indexes", feature = "write"))]
pub(crate) fn index_cell_layout<E>(
    bytes: &[u8],
    at: usize,
    usable: usize,
    page: u32,
    interior: bool,
) -> Result<IndexCellLayout, E> {
    let mut off = at;
    let mut child = 0u32;
    if interior {
        if at + 4 > bytes.len() {
            return Err(Error::CorruptPage { page });
        }
        child = be_u32(bytes, at);
        off += 4;
    }
    let cell_bytes = bytes.get(off..).ok_or(Error::CorruptPage { page })?;
    let (plen, n1) = decode_varint::<E>(cell_bytes)?;
    let plen = plen as usize;
    let local = index_local(usable, plen);
    let start = off + n1;
    let end = start
        .checked_add(local)
        .ok_or(Error::CorruptPage { page })?;
    if end > bytes.len() {
        return Err(Error::CorruptPage { page });
    }
    let mut overflow = 0u32;
    let mut total = (off - at) + n1 + local;
    if plen > local {
        if end + 4 > bytes.len() {
            return Err(Error::CorruptPage { page });
        }
        overflow = be_u32(bytes, end);
        total += 4;
    }
    Ok(IndexCellLayout {
        child,
        payload_len: plen,
        local_len: local,
        overflow,
        payload_off: (off - at) + n1,
        total,
    })
}

#[cfg(any(feature = "indexes", feature = "write"))]
fn parse_index_cell<E>(
    bytes: &[u8],
    at: usize,
    usable: usize,
    page: u32,
    interior: bool,
) -> Result<IndexCell, E> {
    let l = index_cell_layout::<E>(bytes, at, usable, page, interior)?;
    let mut img = AVec::with_capacity(l.total);
    img.extend_from_slice(&bytes[at..at + l.total]);
    pad_cell(&mut img, bytes.get(at + l.total..).unwrap_or(&[]));
    Ok(IndexCell {
        child: l.child,
        bytes: img,
        payload_len: l.payload_len,
        local_len: l.local_len,
        overflow: l.overflow,
        payload_off: l.payload_off,
    })
}

/// Parse all cells of an index leaf page.
#[cfg(any(feature = "indexes", feature = "write"))]
pub fn index_leaf_cells<E>(bytes: &[u8], page: u32, usable: usize) -> Result<AVec<IndexCell>, E> {
    let h = head::<E>(bytes, page)?;
    if h.kind != KIND_LEAF_INDEX {
        return Err(Error::CorruptPage { page });
    }
    let mut out = AVec::new();
    for i in 0..usize::from(h.ncell) {
        let ptr = cell_ptr::<E>(bytes, &h, i, page)?;
        out.push(parse_index_cell::<E>(bytes, ptr, usable, page, false)?);
    }
    Ok(out)
}

/// Parse an index interior page: cells (each with its left child)
/// plus the rightmost child.
#[cfg(any(feature = "indexes", feature = "write"))]
pub fn index_interior_cells<E>(
    bytes: &[u8],
    page: u32,
    usable: usize,
) -> Result<(AVec<IndexCell>, u32), E> {
    let h = head::<E>(bytes, page)?;
    if h.kind != KIND_INTERIOR_INDEX {
        return Err(Error::CorruptPage { page });
    }
    let mut out = AVec::new();
    for i in 0..usize::from(h.ncell) {
        let ptr = cell_ptr::<E>(bytes, &h, i, page)?;
        out.push(parse_index_cell::<E>(bytes, ptr, usable, page, true)?);
    }
    Ok((out, h.rightmost))
}

/// A decoded index entry: the key columns' values followed by the
/// rowid (an Integer) as the last value.
#[cfg(feature = "indexes")]
#[derive(Clone)]
pub struct IndexEntry {
    pub values: AVec<OwnedValue>,
}

#[cfg(feature = "indexes")]
impl IndexEntry {
    pub fn rowid<E>(&self) -> Result<i64, E> {
        match self.values.as_slice().last() {
            Some(OwnedValue::Integer(r)) => Ok(*r),
            _ => Err(Error::CorruptRecord),
        }
    }
}

/// How the entries of the index B-tree rooted at `root` decode:
/// `desc.len() + 1` fields, the last the rowid, or — 0 — every field
/// of a record with no rowid (v0.16, `without_rowid`: a WITHOUT
/// ROWID table's clustered tree or one of its secondary indexes,
/// whose callers pass the tree's full comparison order).
#[cfg(feature = "indexes")]
fn entry_fields<S: Storage>(pager: &Pager<S>, root: u32, desc: &[KeyOrder]) -> usize {
    #[cfg(feature = "without_rowid")]
    if pager.wr.is_raw(root) {
        return 0;
    }
    let _ = (pager, root);
    desc.len() + 1
}

/// Decode an index key payload (a record of `nfields` values; with
/// `nfields == 0`, a record of any length with no rowid — see
/// `entry_fields`).
#[cfg(feature = "indexes")]
pub fn decode_index_entry<E>(payload: &[u8], nfields: usize) -> Result<IndexEntry, E> {
    // The fields go straight into the owned list (no borrowed one
    // first); the checks are `decode_index_values_into`'s.
    // A raw entry (`nfields == 0`, `without_rowid`) is a record of
    // any length with no rowid.
    let raw = cfg!(feature = "without_rowid") && nfields == 0;
    let max = if raw { usize::MAX } else { nfields };
    let mut out = AVec::new();
    crate::record::decode_record_each::<E>(payload, max, &mut |v| {
        out.push(OwnedValue::from_value(v))
    })?;
    // The trailing field is the rowid and must be an integer.
    if !raw
        && (out.len() != nfields || !matches!(out.as_slice().last(), Some(OwnedValue::Integer(_))))
    {
        return Err(Error::CorruptRecord);
    }
    Ok(IndexEntry { values: out })
}

/// `decode_index_entry`'s decode and checks, borrowing the fields
/// from `payload` into `out` (cleared first) instead of owning them.
#[cfg(feature = "indexes")]
fn decode_index_values_into<'a, E>(
    payload: &'a [u8],
    nfields: usize,
    out: &mut AVec<Value<'a>>,
) -> Result<(), E> {
    #[cfg(feature = "without_rowid")]
    if nfields == 0 {
        return decode_record_into::<E>(payload, usize::MAX, out);
    }
    decode_record_into::<E>(payload, nfields, out)?;
    if out.len() != nfields {
        return Err(Error::CorruptRecord);
    }
    // The trailing field is the rowid and must be an integer.
    match out.as_slice().last() {
        Some(Value::Integer(_)) => Ok(()),
        _ => Err(Error::CorruptRecord),
    }
}

/// Every key payload of the index rooted at `root`, raw, in key
/// order (v0.16, `sql`: VACUUM copies indexes byte for byte).
#[cfg(all(feature = "sql", feature = "indexes"))]
pub async fn index_payloads<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
) -> Result<AVec<AVec<u8>>, S::Error> {
    let usable = pager.usable() as usize;
    let mut out: AVec<AVec<u8>> = AVec::new();
    // (page, next action): an interior page's actions alternate
    // descend-child / emit-divider, as `IndexCursor` walks them.
    let mut stack: AVec<(u32, usize)> = AVec::new();
    stack.push((root, 0));
    let mut steps = 0u64;
    while let Some((page, seq)) = stack.pop() {
        steps = steps.saturating_add(1);
        if steps
            > u64::from(pager.page_count())
                .saturating_mul(1024)
                .saturating_add(64)
        {
            return Err(Error::CorruptPage { page });
        }
        let idx = pager.load(page).await?;
        let snap = copy_bytes(pager.frame_data(idx));
        let h = head::<S::Error>(snap.as_slice(), page)?;
        if h.is_leaf() {
            if h.kind != KIND_LEAF_INDEX {
                return Err(Error::CorruptPage { page });
            }
            for c in index_leaf_cells::<S::Error>(snap.as_slice(), page, usable)?.iter() {
                out.push(index_cell_payload(pager, c).await?);
            }
            continue;
        }
        if h.kind != KIND_INTERIOR_INDEX {
            return Err(Error::CorruptPage { page });
        }
        let (cells, rightmost) = index_interior_cells::<S::Error>(snap.as_slice(), page, usable)?;
        let n = cells.len();
        if seq > 2 * n {
            continue;
        }
        stack.push((page, seq + 1));
        if seq % 2 == 1 {
            let Some(c) = cells.as_slice().get((seq - 1) / 2) else {
                return Err(Error::CorruptPage { page });
            };
            out.push(index_cell_payload(pager, c).await?);
        } else {
            let child = match cells.as_slice().get(seq / 2) {
                Some(c) => c.child,
                None => rightmost,
            };
            if child == 0 || child == page {
                return Err(Error::CorruptPage { page });
            }
            stack.push((child, 0));
        }
    }
    Ok(out)
}

/// Reassemble a cell's full key payload (local part + overflow).
#[cfg(feature = "indexes")]
async fn index_cell_payload<S: Storage>(
    pager: &mut Pager<S>,
    cell: &IndexCell,
) -> Result<AVec<u8>, S::Error> {
    let local = copy_bytes(cell.local_bytes());
    assemble_payload(pager, local.as_slice(), cell.payload_len, cell.overflow).await
}

/// Compare two decoded keys field by field under each key
/// column's collation (v0.16); `desc[j].desc` reverses
/// column j's comparison (the rowid field, last, is never in
/// `desc` and always compares ascending), in a database of text
/// encoding `enc`. NULL ordering follows
/// `compare_values` (NULL smallest; reversed under DESC, which is
/// what the oracle does).
#[cfg(feature = "indexes")]
pub fn compare_entries(
    a: &[OwnedValue],
    b: &[OwnedValue],
    desc: &[KeyOrder],
    enc: crate::record::TextEnc,
) -> core::cmp::Ordering {
    use core::cmp::Ordering;
    for j in 0..a.len().min(b.len()) {
        let o = desc.get(j).copied().unwrap_or_default();
        let c = compare_coll_in(&a[j].as_value(), &b[j].as_value(), o.coll, enc);
        let c = if o.desc { c.reverse() } else { c };
        if c != Ordering::Equal {
            return c;
        }
    }
    Ordering::Equal
}

/// `compare_entries` with the second key's fields borrowed (from a
/// page image) rather than owned.
#[cfg(feature = "indexes")]
fn compare_entry_values(
    a: &[OwnedValue],
    b: &[Value<'_>],
    desc: &[KeyOrder],
    enc: crate::record::TextEnc,
) -> core::cmp::Ordering {
    use core::cmp::Ordering;
    for j in 0..a.len().min(b.len()) {
        let o = desc.get(j).copied().unwrap_or_default();
        let c = compare_coll_in(&a[j].as_value(), &b[j], o.coll, enc);
        let c = if o.desc { c.reverse() } else { c };
        if c != Ordering::Equal {
            return c;
        }
    }
    Ordering::Equal
}

/// `index_search_pos` over a page image: parses only the cells the
/// binary search visits, as the pin's `sqlite3BtreeIndexMoveto` does
/// (no walk over every cell; a cell the search reads is validated
/// before it is compared).
#[cfg(feature = "indexes")]
#[allow(clippy::too_many_arguments)]
async fn index_search_raw<S: Storage>(
    pager: &mut Pager<S>,
    bytes: &[u8],
    h: &PageHead,
    page: u32,
    probe: &IndexEntry,
    nfields: usize,
    desc: &[KeyOrder],
) -> Result<(usize, bool), S::Error> {
    use core::cmp::Ordering;
    let usable = pager.usable() as usize;
    let interior = h.kind == KIND_INTERIOR_INDEX;
    let n = usize::from(h.ncell);
    let (mut lo, mut hi) = (0usize, n);
    // A visited cell whose payload is all on the page is compared
    // in place (its fields borrowed from `bytes`); one that spills
    // to overflow pages is reassembled and decoded as before, and so
    // is every cell of a UTF-16 database (`assemble_payload` hands
    // its records over transcoded to UTF-8).
    #[cfg(feature = "utf16")]
    let in_place = crate::utf16::byte_order(pager.text_enc()).is_none();
    #[cfg(not(feature = "utf16"))]
    let in_place = true;
    let mut vals: AVec<Value<'_>> = AVec::new();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let ptr = cell_ptr::<S::Error>(bytes, h, mid, page)?;
        let l = index_cell_layout::<S::Error>(bytes, ptr, usable, page, interior)?;
        let ord = if in_place && l.local_len == l.payload_len {
            let at = ptr + l.payload_off;
            let local = bytes
                .get(at..at + l.local_len)
                .ok_or(Error::CorruptPage { page })?;
            decode_index_values_into::<S::Error>(local, nfields, &mut vals)?;
            compare_entry_values(
                probe.values.as_slice(),
                vals.as_slice(),
                desc,
                pager.text_enc(),
            )
        } else {
            let cell = parse_index_cell::<S::Error>(bytes, ptr, usable, page, interior)?;
            let p = index_cell_payload(pager, &cell).await?;
            let e = decode_index_entry::<S::Error>(p.as_slice(), nfields)?;
            compare_entries(
                probe.values.as_slice(),
                e.values.as_slice(),
                desc,
                pager.text_enc(),
            )
        };
        match ord {
            Ordering::Equal => return Ok((mid, true)),
            Ordering::Less => hi = mid,
            Ordering::Greater => lo = mid + 1,
        }
    }
    Ok((lo, false))
}

/// Find the entry equal to `probe` in the index rooted at `root`: its
/// page and cell, or the leaf and the place it would take. `path` gets
/// the way down.
#[cfg(feature = "indexes")]
async fn find_entry<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    probe: &IndexEntry,
    desc: &[KeyOrder],
    path: &mut AVec<(u32, usize)>,
) -> Result<(u32, usize, bool), S::Error> {
    let nfields = entry_fields(pager, root, desc);
    let mut page = root;
    while path.len() <= MAX_DEPTH {
        let idx = pager.load(page).await?;
        let snap = copy_bytes(pager.frame_data(idx));
        let d = snap.as_slice();
        let h = head::<S::Error>(d, page)?;
        if h.kind != KIND_LEAF_INDEX && h.kind != KIND_INTERIOR_INDEX {
            return Err(Error::Unsupported);
        }
        let (pos, hit) = index_search_raw(pager, d, &h, page, probe, nfields, desc).await?;
        if hit || h.is_leaf() {
            return Ok((page, pos, hit));
        }
        path.push((page, pos));
        page = child_of::<S::Error>(d, &h, pos, page)?;
    }
    Err(Error::CorruptPage { page })
}

// ----------------------------------------------------------------
// Index traversal: ordered cursor with lower-bound seek (v0.3).
// ----------------------------------------------------------------

/// One component of a seek probe: `Min` sorts below every value
/// (including NULL) — it pads a prefix probe to full key length;
/// `Max` sorts above every value (a walk that goes backwards).
#[cfg(feature = "indexes")]
#[derive(Clone)]
pub enum KeyPart {
    Min,
    Val(OwnedValue),
    #[cfg(feature = "expr_index")]
    Max,
}

#[cfg(feature = "indexes")]
pub(crate) fn cmp_entry_probe(
    entry: &[OwnedValue],
    probe: &[KeyPart],
    desc: &[KeyOrder],
    enc: crate::record::TextEnc,
) -> core::cmp::Ordering {
    use core::cmp::Ordering;
    for j in 0..entry.len().min(probe.len()) {
        match &probe[j] {
            KeyPart::Min => return Ordering::Greater,
            #[cfg(feature = "expr_index")]
            KeyPart::Max => return Ordering::Less,
            KeyPart::Val(v) => {
                let o = desc.get(j).copied().unwrap_or_default();
                let c = compare_coll_in(&entry[j].as_value(), &v.as_value(), o.coll, enc);
                let c = if o.desc { c.reverse() } else { c };
                if c != Ordering::Equal {
                    return c;
                }
            }
        }
    }
    Ordering::Equal
}

/// One index page held by a cursor: the page image plus entries
/// decoded on first use, so a seek decodes only the cells its
/// binary search visits and a scan decodes only what it yields.
#[cfg(feature = "indexes")]
#[cfg_attr(feature = "vm", derive(Clone))]
struct LazyPage {
    snap: AVec<u8>,
    page: u32,
    interior: bool,
    ncell: usize,
    rightmost: u32,
    slots: AVec<Option<IndexEntry>>,
}

#[cfg(feature = "indexes")]
impl LazyPage {
    fn new<E>(snap: AVec<u8>, page: u32, interior: bool) -> Result<LazyPage, E> {
        let h = head::<E>(snap.as_slice(), page)?;
        let ncell = usize::from(h.ncell);
        let mut slots = AVec::with_capacity(ncell);
        for _ in 0..ncell {
            slots.push(None);
        }
        Ok(LazyPage {
            snap,
            page,
            interior,
            ncell,
            rightmost: h.rightmost,
            slots,
        })
    }

    /// Decode entry `i` if it is not yet.
    async fn fill<S: Storage>(
        &mut self,
        pager: &mut Pager<S>,
        nfields: usize,
        i: usize,
    ) -> Result<(), S::Error> {
        if matches!(self.slots.as_slice().get(i), Some(Some(_))) {
            return Ok(());
        }
        let e = self.decode(pager, nfields, i).await?;
        let slot = self
            .slots
            .as_mut_slice()
            .get_mut(i)
            .ok_or(Error::CorruptPage { page: self.page })?;
        *slot = Some(e);
        Ok(())
    }

    /// Decode entry `i` from the page image (not cached). A cell
    /// whose payload is all on the page decodes in place from the
    /// image, as `index_search_raw` compares it; one that spills to
    /// overflow pages, and every cell of a UTF-16 database
    /// (`assemble_payload` transcodes its record), is reassembled.
    async fn decode<S: Storage>(
        &self,
        pager: &mut Pager<S>,
        nfields: usize,
        i: usize,
    ) -> Result<IndexEntry, S::Error> {
        let usable = pager.usable() as usize;
        let snap = self.snap.as_slice();
        let h = head::<S::Error>(snap, self.page)?;
        let ptr = cell_ptr::<S::Error>(snap, &h, i, self.page)?;
        #[cfg(feature = "utf16")]
        let in_place = crate::utf16::byte_order(pager.text_enc()).is_none();
        #[cfg(not(feature = "utf16"))]
        let in_place = true;
        let l = index_cell_layout::<S::Error>(snap, ptr, usable, self.page, self.interior)?;
        if in_place && l.local_len == l.payload_len {
            let at = ptr + l.payload_off;
            let local = snap
                .get(at..at + l.local_len)
                .ok_or(Error::CorruptPage { page: self.page })?;
            return decode_index_entry::<S::Error>(local, nfields);
        }
        let cell = parse_index_cell::<S::Error>(snap, ptr, usable, self.page, self.interior)?;
        let p = index_cell_payload(pager, &cell).await?;
        decode_index_entry::<S::Error>(p.as_slice(), nfields)
    }

    /// Entry `i` by value: the cached decode if a search left one
    /// (the slot is emptied; a later `fill` decodes it again), else
    /// a fresh decode that is not cached.
    async fn take_entry<S: Storage>(
        &mut self,
        pager: &mut Pager<S>,
        nfields: usize,
        i: usize,
    ) -> Result<IndexEntry, S::Error> {
        if let Some(e) = self.slots.as_mut_slice().get_mut(i).and_then(Option::take) {
            return Ok(e);
        }
        let e = self.decode(pager, nfields, i).await?;
        if i >= self.slots.len() {
            return Err(Error::CorruptPage { page: self.page });
        }
        Ok(e)
    }

    /// Entry `i`, decoded.
    async fn entry<S: Storage>(
        &mut self,
        pager: &mut Pager<S>,
        nfields: usize,
        i: usize,
    ) -> Result<&IndexEntry, S::Error> {
        self.fill(pager, nfields, i).await?;
        match self.slots.as_slice().get(i) {
            Some(Some(e)) => Ok(e),
            _ => Err(Error::CorruptPage { page: self.page }),
        }
    }

    /// Child `i` of an interior page (`ncell` is the rightmost).
    fn child<E>(&self, i: usize) -> Result<u32, E> {
        if i == self.ncell {
            return Ok(self.rightmost);
        }
        let h = head::<E>(self.snap.as_slice(), self.page)?;
        let ptr = cell_ptr::<E>(self.snap.as_slice(), &h, i, self.page)?;
        if ptr + 4 > self.snap.len() {
            return Err(Error::CorruptPage { page: self.page });
        }
        Ok(be_u32(self.snap.as_slice(), ptr))
    }

    /// The pin's per-page binary search (`sqlite3BtreeIndexMoveto`):
    /// probe the middle cell, halve, stop on an equal entry. Returns
    /// the equal entry's index and `true`, or the lower bound the
    /// search ended at (`lwr`: on an ordered page, the first entry
    /// greater than `probe`) and `false`.
    /// Only the entries the search compares are decoded.
    async fn search<S: Storage>(
        &mut self,
        pager: &mut Pager<S>,
        nfields: usize,
        probe: &[KeyPart],
        desc: &[KeyOrder],
    ) -> Result<(usize, bool), S::Error> {
        let (mut lo, mut hi) = (0usize, self.ncell);
        while lo < hi {
            let mid = lo + (hi - 1 - lo) / 2;
            let enc = pager.text_enc();
            let e = self.entry(pager, nfields, mid).await?;
            match cmp_entry_probe(e.values.as_slice(), probe, desc, enc) {
                core::cmp::Ordering::Less => lo = mid + 1,
                core::cmp::Ordering::Greater => hi = mid,
                core::cmp::Ordering::Equal => return Ok((mid, true)),
            }
        }
        Ok((lo, false))
    }
}

#[cfg(feature = "indexes")]
#[cfg_attr(feature = "vm", derive(Clone))]
enum IdxFrame {
    Unresolved {
        page: u32,
    },
    Leaf {
        page: LazyPage,
        next: usize,
    },
    Interior {
        page: LazyPage,
        /// Next action: even seq = descend child seq/2 (the
        /// rightmost child is at seq == 2*ncell), odd seq
        /// = yield entry (seq-1)/2; past the end = frame done.
        seq: usize,
    },
}

/// An in-order cursor over an index B-tree (interior keys are
/// real entries and are yielded between their subtrees). State
/// lives in the cursor, never in a future (§5.1.2).
#[cfg(feature = "indexes")]
#[cfg_attr(feature = "vm", derive(Clone))]
pub struct IndexCursor {
    stack: AVec<IdxFrame>,
    nfields: usize,
    /// The tree's root (v0.16, `without_rowid`).
    #[cfg(feature = "without_rowid")]
    root: u32,
    /// How entries reach the caller (v0.16, `without_rowid`): a
    /// cursor over a WITHOUT ROWID table's tree yields
    /// `key ... handle` entries, as an index of a rowid table does.
    #[cfg(feature = "without_rowid")]
    view: crate::wr::WrView,
    /// The caller's key order runs past the index's own key columns
    /// (v0.17, `planner`): entries keep the PRIMARY KEY columns after
    /// them, `key ..., primary key columns ..., handle`.
    #[cfg(all(feature = "without_rowid", feature = "planner"))]
    suffix: bool,
    /// It goes backwards (`turn_back`): `next` and `seq` in its frames
    /// are then the position after the entry or child to come.
    #[cfg(feature = "expr_index")]
    back: bool,
}

#[cfg(feature = "indexes")]
impl IndexCursor {
    /// Turns a cursor just opened round: its next entry is the one
    /// before the first it would have given, then those before that.
    /// (A fresh cursor over the whole index starts at its last entry.)
    #[cfg(feature = "expr_index")]
    pub fn turn_back(&mut self) {
        self.back = true;
        // The child each page above the last was left through is not
        // done yet.
        let above = self.stack.len().saturating_sub(1);
        for f in self.stack.as_mut_slice().iter_mut().take(above) {
            if let IdxFrame::Interior { seq, .. } = f {
                *seq = seq.saturating_sub(1);
            }
        }
    }

    fn is_back(&self) -> bool {
        #[cfg(feature = "expr_index")]
        return self.back;
        #[cfg(not(feature = "expr_index"))]
        false
    }

    /// The step at position `at` of `n`, and the position after it.
    fn turn(&self, at: usize, n: usize) -> Option<(usize, usize)> {
        if self.is_back() {
            at.checked_sub(1).map(|i| (i, i))
        } else {
            (at < n).then_some((at, at + 1))
        }
    }

    /// A cursor over the whole index, in key order.
    pub fn new(root: u32, desc: &[KeyOrder]) -> IndexCursor {
        let mut stack = AVec::new();
        stack.push(IdxFrame::Unresolved { page: root });
        IndexCursor {
            stack,
            nfields: desc.len() + 1,
            #[cfg(feature = "without_rowid")]
            root,
            #[cfg(feature = "without_rowid")]
            view: crate::wr::WrView::Unknown,
            #[cfg(all(feature = "without_rowid", feature = "planner"))]
            suffix: false,
            #[cfg(feature = "expr_index")]
            back: false,
        }
    }

    /// A cursor over the whole tree whose entries decode as
    /// `nfields` says (`entry_fields`), never translated.
    pub(crate) fn with_fields(root: u32, desc: &[KeyOrder], nfields: usize) -> IndexCursor {
        let mut c = IndexCursor::new(root, desc);
        c.nfields = nfields;
        #[cfg(feature = "without_rowid")]
        {
            c.view = crate::wr::WrView::Plain;
        }
        c
    }

    /// A cursor positioned at the first entry >= `probe` (a full
    /// key-length probe; pad prefix probes with `KeyPart::Min`).
    pub async fn seek<S: Storage>(
        pager: &mut Pager<S>,
        root: u32,
        desc: &[KeyOrder],
        probe: &[KeyPart],
    ) -> Result<IndexCursor, S::Error> {
        // A WITHOUT ROWID table's tree (v0.16): the probe's rowid
        // part becomes the tree's key-column suffix, and the cursor
        // translates its entries.
        #[cfg(feature = "without_rowid")]
        {
            let view = pager.wr.view_of(root);
            if let crate::wr::WrView::Pk(_) | crate::wr::WrView::Sec(_) = view {
                let (p2, orders) = pager.wr.probe_for(view, probe, desc.len());
                let (mut cur, _) =
                    Self::seek_found(pager, root, orders.as_slice(), p2.as_slice()).await?;
                cur.view = view;
                #[cfg(all(feature = "without_rowid", feature = "planner"))]
                {
                    cur.suffix = pager.wr.past_key(view, desc.len());
                }
                return Ok(cur);
            }
        }
        Ok(Self::seek_found(pager, root, desc, probe).await?.0)
    }

    /// `seek`, plus whether the descent met an entry equal to
    /// `probe` — the pin's `sqlite3BtreeIndexMoveto` result (v0.16:
    /// each page is searched by the pin's binary search,
    /// `LazyPage::search`, so a page whose keys are out of order, in a
    /// damaged file, is searched as the pin searches it). When
    /// found, the cursor yields that entry next.
    pub async fn seek_found<S: Storage>(
        pager: &mut Pager<S>,
        root: u32,
        desc: &[KeyOrder],
        probe: &[KeyPart],
    ) -> Result<(IndexCursor, bool), S::Error> {
        let nfields = entry_fields(pager, root, desc);
        let mut cur = IndexCursor::with_fields(root, desc, nfields);
        cur.stack.clear();
        let mut page = root;
        loop {
            let idx = pager.load(page).await?;
            let snap = copy_bytes(pager.frame_data(idx));
            let h = head::<S::Error>(snap.as_slice(), page)?;
            if h.is_leaf() {
                if h.kind != KIND_LEAF_INDEX {
                    return Err(Error::Unsupported);
                }
                let mut lp = LazyPage::new::<S::Error>(snap, page, false)?;
                let (pos, found) = lp.search(pager, nfields, probe, desc).await?;
                cur.stack.push(IdxFrame::Leaf {
                    page: lp,
                    next: pos,
                });
                return Ok((cur, found));
            }
            if h.kind != KIND_INTERIOR_INDEX {
                return Err(Error::Unsupported);
            }
            let mut lp = LazyPage::new::<S::Error>(snap, page, true)?;
            // First divider >= probe (Equal only for a full-key
            // probe: prefix probes pad with Min and can never be
            // Equal to a real entry).
            let (i, equal) = lp.search(pager, nfields, probe, desc).await?;
            if equal {
                // The divider itself is the lower bound; yield it
                // next, then continue with its right subtree.
                cur.stack.push(IdxFrame::Interior {
                    page: lp,
                    seq: 2 * i + 1,
                });
                return Ok((cur, true));
            }
            // Descend into child i; when it is exhausted this
            // frame yields divider i next (or is done, when i is
            // the rightmost child).
            let next_page = lp.child::<S::Error>(i)?;
            cur.stack.push(IdxFrame::Interior {
                page: lp,
                seq: 2 * i + 1,
            });
            page = next_page;
        }
    }

    async fn resolve<S: Storage>(
        &mut self,
        pager: &mut Pager<S>,
        page: u32,
    ) -> Result<IdxFrame, S::Error> {
        let idx = pager.load(page).await?;
        let snap = copy_bytes(pager.frame_data(idx));
        let h = head::<S::Error>(snap.as_slice(), page)?;
        if h.is_leaf() {
            if h.kind != KIND_LEAF_INDEX {
                return Err(Error::Unsupported);
            }
            let page = LazyPage::new::<S::Error>(snap, page, false)?;
            return Ok(IdxFrame::Leaf {
                next: if self.is_back() { page.ncell } else { 0 },
                page,
            });
        }
        if h.kind != KIND_INTERIOR_INDEX {
            return Err(Error::Unsupported);
        }
        let page = LazyPage::new::<S::Error>(snap, page, true)?;
        Ok(IdxFrame::Interior {
            seq: if self.is_back() {
                2 * page.ncell + 1
            } else {
                0
            },
            page,
        })
    }

    /// An entry as the caller sees it (v0.16: a WITHOUT ROWID
    /// tree's entries translated, `crate::wr`).
    #[inline(always)]
    fn yield_entry<S: Storage>(
        &self,
        pager: &mut Pager<S>,
        e: IndexEntry,
    ) -> Result<Option<IndexEntry>, S::Error> {
        #[cfg(feature = "without_rowid")]
        if let crate::wr::WrView::Pk(_) | crate::wr::WrView::Sec(_) = self.view {
            #[cfg(all(feature = "without_rowid", feature = "planner"))]
            if self.suffix {
                let mut values = e.values.clone();
                let h = pager.wr.translate::<S::Error>(self.view, e)?.rowid()?;
                values.push(OwnedValue::Integer(h));
                return Ok(Some(IndexEntry { values }));
            }
            return Ok(Some(pager.wr.translate::<S::Error>(self.view, e)?));
        }
        let _ = pager;
        Ok(Some(e))
    }

    /// The next entry in key order, if any.
    pub async fn next_entry<S: Storage>(
        &mut self,
        pager: &mut Pager<S>,
    ) -> Result<Option<IndexEntry>, S::Error> {
        #[cfg(feature = "without_rowid")]
        {
            use crate::wr::WrView;
            if self.view == WrView::Unknown {
                self.view = pager.wr.view_of(self.root);
                if self.view != WrView::Plain {
                    self.nfields = 0;
                }
            }
        }
        loop {
            match self.stack.as_slice().last() {
                None => return Ok(None),
                Some(IdxFrame::Unresolved { page }) => {
                    let page = *page;
                    self.stack.pop();
                    let frame = self.resolve(pager, page).await?;
                    self.stack.push(frame);
                }
                Some(IdxFrame::Leaf { .. }) => {
                    let frame = self.stack.pop().expect("leaf frame");
                    if let IdxFrame::Leaf { mut page, next } = frame {
                        let Some((at, next)) = self.turn(next, page.ncell) else {
                            continue;
                        };
                        let e = page.take_entry(pager, self.nfields, at).await?;
                        self.stack.push(IdxFrame::Leaf { page, next });
                        return self.yield_entry(pager, e);
                    }
                    unreachable!()
                }
                Some(IdxFrame::Interior { .. }) => {
                    let frame = self.stack.pop().expect("interior frame");
                    if let IdxFrame::Interior { mut page, seq } = frame {
                        let Some((at, seq)) = self.turn(seq, 2 * page.ncell + 1) else {
                            continue; // frame exhausted
                        };
                        if at % 2 == 1 {
                            let e = page.take_entry(pager, self.nfields, at / 2).await?;
                            self.stack.push(IdxFrame::Interior { page, seq });
                            return self.yield_entry(pager, e);
                        }
                        let child = page.child::<S::Error>(at / 2)?;
                        self.stack.push(IdxFrame::Interior { page, seq });
                        self.stack.push(IdxFrame::Unresolved { page: child });
                    } else {
                        unreachable!()
                    }
                }
            }
        }
    }
}

/// Whether `entry`'s first `prefix.len()` key fields equal
/// `prefix` (direction-independent field equality, under each
/// key column's collation — v0.16).
#[cfg(feature = "indexes")]
fn prefix_matches(entry: &IndexEntry, prefix: &[OwnedValue], desc: &[KeyOrder]) -> bool {
    for (j, p) in prefix.iter().enumerate() {
        let Some(v) = entry.values.as_slice().get(j) else {
            return false;
        };
        let coll = desc.get(j).map(|o| o.coll).unwrap_or_default();
        if compare_coll(&v.as_value(), &p.as_value(), coll) != core::cmp::Ordering::Equal {
            return false;
        }
    }
    true
}

/// All rowids whose index key starts with `prefix` (the planner's
/// secondary-index lookup; seek-positioned, then a bounded scan).
#[cfg(feature = "indexes")]
pub async fn index_prefix_rowids<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    desc: &[KeyOrder],
    prefix: &[OwnedValue],
) -> Result<AVec<i64>, S::Error> {
    #[cfg(feature = "without_rowid")]
    {
        let view = pager.wr.view_of(root);
        if let crate::wr::WrView::Pk(_) | crate::wr::WrView::Sec(_) = view {
            return crate::wr::prefix_handles(pager, root, view, prefix).await;
        }
    }
    let mut probe: AVec<KeyPart> = AVec::new();
    for v in prefix {
        probe.push(KeyPart::Val(v.clone()));
    }
    while probe.len() < desc.len() + 1 {
        probe.push(KeyPart::Min);
    }
    let mut cur = IndexCursor::seek(pager, root, desc, probe.as_slice()).await?;
    let mut out = AVec::new();
    while let Some(e) = cur.next_entry(pager).await? {
        if !prefix_matches(&e, prefix, desc) {
            break;
        }
        out.push(e.rowid()?);
    }
    Ok(out)
}

/// `PRAGMA integrity_check`'s index probe for one row (v0.16,
/// `sql`): whether the entry `key` + `rowid` is found by the pin's
/// seek (`sqlite3BtreeIndexMoveto`: each page binary-searched, see
/// `LazyPage::search`), and — for a `unique` index — whether the entry
/// after it does not sort above `key` (the pin's `OP_Next` +
/// `OP_IdxGT`: "non-unique entry"). Only the cells the search
/// visits are decoded, as on the pin, so damage elsewhere on a
/// page does not stop the check.
#[cfg(all(feature = "indexes", feature = "sql"))]
pub async fn index_check_entry<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    desc: &[KeyOrder],
    key: &[OwnedValue],
    rowid: i64,
    unique: bool,
) -> Result<(bool, bool), S::Error> {
    let mut full: AVec<OwnedValue> = AVec::new();
    // A WITHOUT ROWID table's secondary index (v0.16): the entry
    // ends with the row's key columns, not a rowid.
    #[cfg(feature = "without_rowid")]
    let wr_orders;
    #[cfg(feature = "without_rowid")]
    let desc = match pager.wr.view_of(root) {
        crate::wr::WrView::Sec(i) => {
            let (f, o) = pager.wr.sec_full::<S::Error>(i, key, rowid)?;
            full = f;
            wr_orders = o;
            wr_orders.as_slice()
        }
        _ => {
            full.extend_from_slice(key);
            full.push(OwnedValue::Integer(rowid));
            desc
        }
    };
    #[cfg(not(feature = "without_rowid"))]
    {
        full.extend_from_slice(key);
        full.push(OwnedValue::Integer(rowid));
    }
    // The in-order successor so far: the divider after the child
    // the descent last went left of.
    let mut succ: Option<(u32, usize)> = None;
    let mut page = root;
    let mut budget = pager.page_count();
    loop {
        budget = budget.checked_sub(1).ok_or(Error::CorruptPage { page })?;
        let snap = page_copy(pager, page).await?;
        let h = head::<S::Error>(snap.as_slice(), page)?;
        let interior = match h.kind {
            KIND_INTERIOR_INDEX => true,
            KIND_LEAF_INDEX => false,
            _ => return Err(Error::CorruptPage { page }),
        };
        let n = usize::from(h.ncell);
        let (mut lo, mut hi) = (0usize, n);
        let mut hit = None;
        while lo < hi {
            let mid = lo + (hi - 1 - lo) / 2;
            let rec = index_payload_at(pager, snap.as_slice(), &h, mid, page).await?;
            match pin_rec_cmp(rec.as_slice(), full.as_slice(), desc, pager.text_enc()) {
                Some(c) if c < 0 => lo = mid + 1,
                Some(c) if c > 0 => hi = mid,
                Some(_) => {
                    hit = Some(mid);
                    break;
                }
                // Corrupt and so "equal": the pin's seek fails.
                None => return Err(Error::CorruptRecord),
            }
        }
        if let Some(i) = hit {
            if !unique {
                return Ok((true, false));
            }
            let next = if interior {
                // The leftmost entry of the subtree right of it.
                let mut p = child_at(pager, snap.as_slice(), &h, i + 1, page).await?;
                loop {
                    budget = budget
                        .checked_sub(1)
                        .ok_or(Error::CorruptPage { page: p })?;
                    let d = page_copy(pager, p).await?;
                    let hh = head::<S::Error>(d.as_slice(), p)?;
                    if hh.kind == KIND_LEAF_INDEX {
                        break if hh.ncell == 0 {
                            None
                        } else {
                            Some(index_payload_at(pager, d.as_slice(), &hh, 0, p).await?)
                        };
                    }
                    if hh.kind != KIND_INTERIOR_INDEX {
                        return Err(Error::CorruptPage { page: p });
                    }
                    p = child_at(pager, d.as_slice(), &hh, 0, p).await?;
                }
            } else if i + 1 < n {
                Some(index_payload_at(pager, snap.as_slice(), &h, i + 1, page).await?)
            } else if let Some((sp, si)) = succ {
                let d = page_copy(pager, sp).await?;
                let hh = head::<S::Error>(d.as_slice(), sp)?;
                Some(index_payload_at(pager, d.as_slice(), &hh, si, sp).await?)
            } else {
                None
            };
            // `OP_IdxGT` over the key columns: a key-prefix tie (the
            // pin's `default_rc` -1) or less is a duplicate.
            let dup = match next {
                Some(rec) => {
                    match pin_rec_cmp_from(rec.as_slice(), key, desc, false, pager.text_enc()) {
                        Some(c) => c <= 0,
                        None => return Err(Error::CorruptRecord),
                    }
                }
                None => false,
            };
            return Ok((true, dup));
        }
        if !interior {
            return Ok((false, false));
        }
        if lo < n {
            succ = Some((page, lo));
        }
        page = child_at(pager, snap.as_slice(), &h, lo, page).await?;
    }
}

/// The pin's index-record comparison (`xRecordCompare`, v0.16,
/// `sql`): index cell payload `rec` against the full key `probe`
/// (key values + rowid) under `desc`, field by field from the raw
/// record — a field's body is read only when its type needs it, so
/// a damaged record compares as the pin's does (its fast paths for
/// an integer or BINARY text first field included). `None` is the
/// pin's corruption verdict (`errCode`), which it reports only if
/// the comparison then reads as equal.
#[cfg(all(feature = "indexes", feature = "sql"))]
fn pin_rec_cmp(
    rec: &[u8],
    probe: &[OwnedValue],
    desc: &[KeyOrder],
    enc: crate::record::TextEnc,
) -> Option<i32> {
    let b = |i: usize| rec.get(i).copied().unwrap_or(0);
    let o0 = desc.first().copied().unwrap_or_default();
    let (r1, r2) = if o0.desc { (1, -1) } else { (-1, 1) };
    if probe.len() <= 13 {
        match probe.first() {
            Some(OwnedValue::Integer(v)) => {
                let st = u32::from(b(1));
                let at = usize::from(b(0) & 0x3f);
                if matches!(st, 1..=6 | 8 | 9) {
                    let lhs = rec_int(rec, at, st);
                    return Some(if *v > lhs {
                        r1
                    } else if *v < lhs {
                        r2
                    } else if probe.len() > 1 {
                        return pin_rec_cmp_from(rec, probe, desc, true, enc);
                    } else {
                        0
                    });
                }
            }
            Some(OwnedValue::Text(z))
                if o0.coll == crate::record::Coll::Binary
                    && enc == crate::record::TextEnc::Utf8 =>
            {
                let (st, _) = rec_varint32(rec, 1);
                if st < 12 {
                    return Some(r1);
                }
                if st & 1 == 0 {
                    return Some(r2);
                }
                let hdr = usize::from(b(0));
                let n = ((st - 12) / 2) as usize;
                if hdr + n > rec.len() {
                    return None;
                }
                let body = rec.get(hdr..hdr + n).unwrap_or_default();
                let k = n.min(z.len());
                return Some(match body.get(..k).cmp(&z.as_slice().get(..k)) {
                    core::cmp::Ordering::Greater => r2,
                    core::cmp::Ordering::Less => r1,
                    core::cmp::Ordering::Equal => match n.cmp(&z.len()) {
                        core::cmp::Ordering::Equal if probe.len() > 1 => {
                            return pin_rec_cmp_from(rec, probe, desc, true, enc);
                        }
                        core::cmp::Ordering::Equal => 0,
                        core::cmp::Ordering::Greater => r2,
                        core::cmp::Ordering::Less => r1,
                    },
                });
            }
            _ => {}
        }
    }
    pin_rec_cmp_from(rec, probe, desc, false, enc)
}

/// `sqlite3VdbeRecordCompareWithSkip` (see `pin_rec_cmp`); `skip`
/// starts at the second field, the first known equal.
#[cfg(all(feature = "indexes", feature = "sql"))]
fn pin_rec_cmp_from(
    rec: &[u8],
    probe: &[OwnedValue],
    desc: &[KeyOrder],
    skip: bool,
    enc: crate::record::TextEnc,
) -> Option<i32> {
    use crate::record::{Coll, Value, compare_coll, compare_coll_in};
    let b = |i: usize| rec.get(i).copied().unwrap_or(0);
    let nkey = rec.len() as u64;
    let (mut idx1, hdr, mut d1, mut i) = if skip {
        let (s1, n) = rec_varint32(rec, 1);
        let hdr = u64::from(b(0));
        (1 + n, hdr, hdr + u64::from(rec_serial_len(s1)), 1usize)
    } else {
        let (hdr, n) = rec_varint32(rec, 0);
        (n, u64::from(hdr), u64::from(hdr), 0usize)
    };
    if d1 > nkey {
        return None;
    }
    let ord = |o: core::cmp::Ordering| o as i32;
    loop {
        let rhs = probe.get(i)?;
        let at = d1 as usize;
        let mut st = u32::from(b(idx1));
        let rc = match rhs {
            OwnedValue::Integer(_) | OwnedValue::Real(_) => {
                if st >= 10 {
                    if st == 10 { -1 } else { 1 }
                } else if st == 0 {
                    -1
                } else {
                    let lhs = if st == 7 {
                        Value::Real(f64::from_bits(rec_int(rec, at, 6) as u64))
                    } else {
                        Value::Integer(rec_int(rec, at, st))
                    };
                    ord(compare_coll(&lhs, &rhs.as_value(), Coll::Binary))
                }
            }
            OwnedValue::Text(z) => {
                st = rec_varint32(rec, idx1).0;
                if st < 12 {
                    -1
                } else if st & 1 == 0 {
                    1
                } else {
                    let n = u64::from((st - 12) / 2);
                    if d1 + n > nkey {
                        return None;
                    }
                    let body = rec.get(at..at + n as usize).unwrap_or_default();
                    let coll = desc.get(i).map(|o| o.coll).unwrap_or_default();
                    ord(compare_coll_in(
                        &Value::Text(body),
                        &Value::Text(z.as_slice()),
                        coll,
                        enc,
                    ))
                }
            }
            OwnedValue::Blob(z) => {
                st = rec_varint32(rec, idx1).0;
                if st < 12 || st & 1 == 1 {
                    -1
                } else {
                    let n = u64::from((st - 12) / 2);
                    if d1 + n > nkey {
                        return None;
                    }
                    let body = rec.get(at..at + n as usize).unwrap_or_default();
                    ord(body.cmp(z.as_slice()))
                }
            }
            OwnedValue::Null => {
                let nan = st == 7 && f64::from_bits(rec_int(rec, at, 6) as u64).is_nan();
                if st == 0 || st == 10 || nan { 0 } else { 1 }
            }
        };
        if rc != 0 {
            let flip = desc.get(i).is_some_and(|o| o.desc);
            return Some(if flip { -rc } else { rc });
        }
        i += 1;
        if i == probe.len() {
            return Some(0);
        }
        d1 += u64::from(rec_serial_len(st));
        if d1 > nkey {
            return Some(0);
        }
        idx1 += if st < 0x80 { 1 } else { rec_varint_len(st) };
        if idx1 as u64 >= hdr {
            return None;
        }
    }
}

/// A big-endian integer of serial type `st` (1..=6, 8, 9) at `at`;
/// bytes past the record read as 0 (the pin reads into its page
/// buffer's slack).
#[cfg(all(feature = "indexes", feature = "sql"))]
fn rec_int(rec: &[u8], at: usize, st: u32) -> i64 {
    let n = match st {
        1..=4 => st as usize,
        5 => 6,
        6 => 8,
        8 => return 0,
        9 => return 1,
        _ => return 0,
    };
    let mut v: i64 = if rec.get(at).is_some_and(|c| *c & 0x80 != 0) {
        -1
    } else {
        0
    };
    for k in 0..n {
        v = (v << 8) | i64::from(rec.get(at + k).copied().unwrap_or(0));
    }
    v
}

/// `getVarint32` at `at` (missing bytes read as 0).
#[cfg(all(feature = "indexes", feature = "sql"))]
fn rec_varint32(rec: &[u8], at: usize) -> (u32, usize) {
    match rec.get(at..).map(decode_varint::<()>) {
        Some(Ok((v, n))) => (u32::try_from(v).unwrap_or(u32::MAX), n),
        _ => (0, 1),
    }
}

#[cfg(all(feature = "indexes", feature = "sql"))]
fn rec_serial_len(t: u32) -> u32 {
    match t {
        0..=4 => t,
        5 => 6,
        6 | 7 => 8,
        8..=11 => 0,
        _ => (t - 12) / 2,
    }
}

#[cfg(all(feature = "indexes", feature = "sql"))]
fn rec_varint_len(v: u32) -> usize {
    match v {
        0..=0x7f => 1,
        0x80..=0x3fff => 2,
        0x4000..=0x1f_ffff => 3,
        0x20_0000..=0xfff_ffff => 4,
        _ => 5,
    }
}

/// A copy of page `page`'s image.
#[cfg(any(feature = "sql", feature = "autovacuum"))]
pub(crate) async fn page_copy<S: Storage>(
    pager: &mut Pager<S>,
    page: u32,
) -> Result<AVec<u8>, S::Error> {
    let idx = pager.load(page).await?;
    Ok(copy_bytes(pager.frame_data(idx)))
}

/// Index page cell `i`'s full payload.
#[cfg(all(feature = "indexes", feature = "sql"))]
async fn index_payload_at<S: Storage>(
    pager: &mut Pager<S>,
    snap: &[u8],
    h: &PageHead,
    i: usize,
    page: u32,
) -> Result<AVec<u8>, S::Error> {
    let usable = pager.usable() as usize;
    let at = cell_ptr::<S::Error>(snap, h, i, page)?;
    let c = parse_index_cell::<S::Error>(snap, at, usable, page, h.kind == KIND_INTERIOR_INDEX)?;
    index_cell_payload(pager, &c).await
}

/// Interior index page child `i` (`ncell` is the rightmost).
#[cfg(all(feature = "indexes", feature = "sql"))]
async fn child_at<S: Storage>(
    pager: &mut Pager<S>,
    snap: &[u8],
    h: &PageHead,
    i: usize,
    page: u32,
) -> Result<u32, S::Error> {
    if i >= usize::from(h.ncell) {
        return Ok(h.rightmost);
    }
    let at = cell_ptr::<S::Error>(snap, h, i, page)?;
    let _ = pager;
    snap.get(at..at + 4)
        .map(|_| be_u32(snap, at))
        .ok_or(Error::CorruptPage { page })
}

/// The first rowid whose index key starts with `prefix`, if any
/// (the UNIQUE pre-check).
#[cfg(feature = "indexes")]
pub async fn index_first_with_prefix<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    desc: &[KeyOrder],
    prefix: &[OwnedValue],
) -> Result<Option<i64>, S::Error> {
    let rowids = index_prefix_rowids(pager, root, desc, prefix).await?;
    Ok(rowids.as_slice().first().copied())
}
