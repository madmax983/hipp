//! Writing to a B-tree: rows and index entries put in, replaced and
//! taken out, and whole trees freed. The steps and their order (overflow
//! pages first, then the cell, then the balance) are those of the pin's
//! `sqlite3BtreeInsert`, `sqlite3BtreeDelete` and `clearDatabasePage`.

use super::balance::{Node, Path, balance};
use super::node::{LEAF, PageBuf, cell_chain, cell_len};
use super::*;

/// Page `page`'s frame `idx`, to edit in place.
fn frame_buf<S: Storage>(pager: &mut Pager<S>, idx: usize, page: u32) -> PageBuf<'_> {
    PageBuf {
        hdr: if page == 1 { 100 } else { 0 },
        usable: pager.usable() as usize,
        secure: pager.wipes(),
        d: pager.frame_data_mut(idx),
    }
}

/// The page number the pin asks for when it follows page `prev` of an
/// overflow chain with another (0: the first).
fn chain_near<S: Storage>(pager: &Pager<S>, prev: u32) -> u32 {
    #[cfg(feature = "autovacuum")]
    if pager.autovac() {
        let ps = pager.page_size();
        let mut p = prev + 1;
        while crate::autovac::is_ptrmap(pager.usable(), ps, p)
            || p == crate::autovac::pending_page(ps)
        {
            p += 1;
        }
        return p;
    }
    let _ = pager;
    prev
}

/// Append the first `local_len` bytes of `payload` to `cell` and, when it
/// is longer, the first page of the overflow chain written for the rest
/// (`fillInCell`). A cell takes at least 4 bytes.
async fn fill_cell<S: Storage>(
    pager: &mut Pager<S>,
    cell: &mut AVec<u8>,
    payload: &[u8],
    local_len: usize,
) -> Result<(), S::Error> {
    let (local, mut rest) = payload.split_at(local_len);
    cell.extend_from_slice(local);
    let per = pager.usable() as usize - 4;
    let mut prev = 0u32;
    while !rest.is_empty() {
        let near = chain_near(pager, prev);
        let (page, _) = pager.alloc_page(near).await?;
        if prev == 0 {
            cell.extend_from_slice(&page.to_be_bytes());
        } else {
            // A long chain outgrows the cache, so the page may have been
            // spilled: `dirty_page`, never a plain `load`.
            let idx = pager.dirty_page(prev).await?;
            put_be_u32(pager.frame_data_mut(idx), 0, page);
        }
        let (now, later) = rest.split_at(rest.len().min(per));
        let idx = pager.dirty_page(page).await?;
        let d = pager.frame_data_mut(idx);
        put_be_u32(d, 0, 0);
        d[4..4 + now.len()].copy_from_slice(now);
        rest = later;
        prev = page;
    }
    while cell.len() < 4 {
        cell.push(0);
    }
    Ok(())
}

/// Free an overflow chain of `n` pages starting at `page`
/// (`clearCellOverflow`).
async fn free_chain<S: Storage>(
    pager: &mut Pager<S>,
    mut page: u32,
    mut n: usize,
) -> Result<(), S::Error> {
    while n > 0 {
        n -= 1;
        if page < 2 {
            return Err(Error::CorruptPage { page: page.into() });
        }
        let next = if n > 0 {
            let idx = pager.load(page).await?;
            be_u32(pager.frame_data(idx), 0)
        } else {
            0
        };
        pager.free_page(page).await?;
        page = next;
    }
    Ok(())
}

/// Put `cell` (in leaf form) at `pos` of `page`, `path` leading there,
/// instead of the cell already there when `replace`.
async fn place<S: Storage>(
    pager: &mut Pager<S>,
    mut path: Path,
    page: u32,
    pos: usize,
    replace: bool,
    mut cell: AVec<u8>,
    bulk: bool,
) -> Result<(), S::Error> {
    let bad = || Error::CorruptPage { page: page.into() };
    // The smallest build has no UPDATE.
    let replace = replace && cfg!(any(feature = "write", feature = "indexes"));
    let usable = pager.usable() as usize;
    let mut room = 0;
    if replace {
        let idx = pager.load(page).await?;
        let b = frame_buf(pager, idx, page);
        let kind = b.kind();
        let (at, len) = b.cell(pos).ok_or_else(bad)?;
        let old = &b.d[at..at + len];
        let chain = cell_chain(kind, usable, old);
        if kind & LEAF == 0 {
            // An entry on an interior page keeps its child.
            let mut c = copy_bytes(&old[..4]);
            c.extend_from_slice(cell.as_slice());
            let n = cell_len(kind, usable, c.as_slice()).ok_or_else(bad)?;
            c.truncate(n);
            cell = c;
        }
        if let Some((first, n)) = chain {
            free_chain(pager, first, n).await?;
        } else if len == cell.len() && !(pager.maps() && len >= (usable - 12) * 32 / 255 - 23) {
            let idx = pager.dirty_page(page).await?;
            pager.frame_data_mut(idx)[at..at + len].copy_from_slice(cell.as_slice());
            return Ok(());
        }
        room = len + 2;
    }
    let idx = pager.load(page).await?;
    let free = frame_buf(pager, idx, page).free().ok_or_else(bad)?;
    if cell.len() + 2 <= free + room {
        // The common case: the page is edited where it is.
        let idx = pager.dirty_page(page).await?;
        let mut b = frame_buf(pager, idx, page);
        if replace {
            b.remove(pos).ok_or_else(bad)?;
        }
        let free = if replace {
            b.free().ok_or_else(bad)?
        } else {
            free
        };
        return b.insert(pos, cell.as_slice(), free).ok_or_else(bad);
    }
    let mut node = Node::load(pager, page).await?;
    if replace {
        node.remove(pos).ok_or_else(bad)?;
    }
    node.put(pos, cell).ok_or_else(bad)?;
    balance(pager, &mut path, node, None, bulk).await?;
    Ok(())
}

/// Take cell `pos` off leaf `page`, its overflow chain first.
async fn take_out<S: Storage>(
    pager: &mut Pager<S>,
    mut path: Path,
    page: u32,
    pos: usize,
) -> Result<(), S::Error> {
    let bad = || Error::CorruptPage { page: page.into() };
    let usable = pager.usable() as usize;
    let idx = pager.load(page).await?;
    let b = frame_buf(pager, idx, page);
    let (at, len) = b.cell(pos).ok_or_else(bad)?;
    let free = b.free().ok_or_else(bad)? + len + 2;
    if let Some((first, n)) = cell_chain(b.kind(), usable, &b.d[at..at + len]) {
        free_chain(pager, first, n).await?;
    }
    if path.is_empty() || free * 3 <= usable * 2 {
        let idx = pager.dirty_page(page).await?;
        return frame_buf(pager, idx, page).remove(pos).ok_or_else(bad);
    }
    let mut node = Node::load(pager, page).await?;
    node.remove(pos).ok_or_else(bad)?;
    balance(pager, &mut path, node, None, false).await?;
    Ok(())
}

// ----------------------------------------------------------------
// Tables
// ----------------------------------------------------------------

/// Where a row is in its table, or would go: found before the row's
/// index entries are written and used after, as the pin's cursor is. It
/// stays good while only other trees change.
pub struct RowSlot {
    path: Path,
    page: u32,
    pos: usize,
    hit: bool,
}

impl RowSlot {
    /// The row is there already.
    #[cfg(all(feature = "sql", feature = "indexes"))]
    pub(crate) fn is_hit(&self) -> bool {
        self.hit
    }
}

/// The slot of (rowid, payload) in the table rooted at `root`; an error
/// when the row exists, unless it is to be replaced.
pub async fn row_slot<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    rowid: i64,
    payload: &[u8],
    replace: bool,
) -> Result<RowSlot, S::Error> {
    let mut path = AVec::new();
    let _ = payload;
    // A WITHOUT ROWID table (v0.16): the handle takes the row's key,
    // which finds the entry when it is stored.
    #[cfg(feature = "without_rowid")]
    if let Some(t) = pager.wr.table_of(root) {
        crate::wr::claim(pager, t, rowid, payload).await?;
        return Ok(RowSlot {
            path,
            page: root,
            pos: 0,
            hit: false,
        });
    }
    let (page, pos, hit) = find_row(pager, root, rowid, Some(&mut path)).await?;
    if hit && !replace {
        return Err(Error::Schema {
            kind: SchemaKind::DuplicateRowid,
        });
    }
    Ok(RowSlot {
        path,
        page,
        pos,
        hit,
    })
}

/// A WITHOUT ROWID table is one of its own indexes, and the pin writes
/// them newest first. When a row's index entries reach the table's own
/// tree (`index` is `root`), the row goes in there, before the older
/// indexes' entries, and [`store_row`] has nothing left to do.
#[cfg(feature = "without_rowid")]
pub async fn store_in_turn<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    index: u32,
    payload: &[u8],
    slot: &mut RowSlot,
) -> Result<(), S::Error> {
    if index == root
        && let Some(t) = pager.wr.table_of(root)
    {
        crate::wr::put(pager, t, payload).await?;
        slot.hit = true;
    }
    Ok(())
}

/// Store (rowid, payload) at `slot` of the table rooted at `root`, whose
/// page number never changes. A row there is overwritten when the payload
/// is of the same length, else replaced, which never rebalances for the
/// space it frees.
pub async fn store_row<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    rowid: i64,
    payload: &[u8],
    slot: RowSlot,
) -> Result<(), S::Error> {
    // A WITHOUT ROWID table (v0.16): the row goes into the clustered
    // tree under its key.
    #[cfg(feature = "without_rowid")]
    if let Some(t) = pager.wr.table_of(root) {
        if slot.hit {
            return Ok(());
        }
        return crate::wr::put(pager, t, payload).await;
    }
    let _ = root;
    #[cfg(feature = "utf16")]
    let conv = stored_record::<S::Error>(pager.text_enc(), payload)?;
    #[cfg(feature = "utf16")]
    let payload = conv.as_ref().map_or(payload, |c| c.as_slice());
    let usable = pager.usable() as usize;
    let RowSlot {
        path,
        page,
        pos,
        hit,
    } = slot;
    #[cfg(any(feature = "write", feature = "sql"))]
    if hit {
        let idx = pager.load(page).await?;
        let m = leaf_cell_meta::<S::Error>(pager.frame_data(idx), page, usable, pos)?;
        if m.payload_len == payload.len() {
            return overwrite(pager, page, m.local_off, m.local_len, m.overflow, payload).await;
        }
    }
    let mut cell = AVec::new();
    encode_varint(payload.len() as u64, &mut cell);
    encode_varint(rowid as u64, &mut cell);
    let local = table_leaf_local(usable, payload.len());
    fill_cell(pager, &mut cell, payload, local).await?;
    place(pager, path, page, pos, hit, cell, false).await
}

/// Insert (rowid, payload) into the table rooted at `root`.
pub async fn btree_insert<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    rowid: i64,
    payload: &[u8],
) -> Result<(), S::Error> {
    let slot = row_slot(pager, root, rowid, payload, false).await?;
    store_row(pager, root, rowid, payload, slot).await
}

/// Store `payload` as row `rowid`, in place of the row there if any: the
/// pin's insert at the cursor of the row an UPDATE changes.
pub async fn btree_replace<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    rowid: i64,
    payload: &[u8],
) -> Result<(), S::Error> {
    let slot = row_slot(pager, root, rowid, payload, true).await?;
    store_row(pager, root, rowid, payload, slot).await
}

/// Write `payload` over one of the same length (`btreeOverwriteCell`),
/// touching only the pages whose bytes differ: its local part, at
/// `off..off + len` of `page`, then the overflow chain from `next`.
#[cfg(any(feature = "write", feature = "sql"))]
async fn overwrite<S: Storage>(
    pager: &mut Pager<S>,
    mut page: u32,
    mut off: usize,
    mut len: usize,
    mut next: u32,
    mut payload: &[u8],
) -> Result<(), S::Error> {
    let per = pager.usable() as usize - 4;
    loop {
        let (part, rest) = payload.split_at(len.min(payload.len()));
        let bad = Error::CorruptPage { page: page.into() };
        let idx = pager.load(page).await?;
        let Some(now) = pager.frame_data(idx).get(off..off + part.len()) else {
            return Err(bad);
        };
        if now != part {
            let idx = pager.dirty_page(page).await?;
            pager.frame_data_mut(idx)[off..off + part.len()].copy_from_slice(part);
        }
        if rest.is_empty() {
            return Ok(());
        }
        (page, off, len, payload) = (next, 4, per, rest);
        let idx = pager.load(page).await?;
        next = be_u32(pager.frame_data(idx), 0);
    }
}

/// Delete the row `rowid` from the table rooted at `root`.
/// Returns whether a row was present.
pub async fn btree_delete<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    rowid: i64,
) -> Result<bool, S::Error> {
    // A WITHOUT ROWID table (v0.16): the handle's row leaves the
    // clustered tree.
    #[cfg(feature = "without_rowid")]
    if let Some(t) = pager.wr.table_of(root) {
        return crate::wr::delete(pager, t, rowid).await;
    }
    let mut path = AVec::new();
    let (page, pos, hit) = find_row(pager, root, rowid, Some(&mut path)).await?;
    if hit {
        take_out(pager, path, page, pos).await?;
    }
    Ok(hit)
}

// ----------------------------------------------------------------
// Indexes
// ----------------------------------------------------------------

/// Insert the key `payload` (a full index record) into the index
/// rooted at `root`. The root page number never changes.
/// Duplicate full keys (same columns AND rowid) are a
/// `DuplicateRowid` schema error — they can only arise from an
/// engine bug, since UNIQUE conflicts are pre-checked by the
/// session layer on the key columns alone.
#[cfg(feature = "indexes")]
pub async fn index_insert<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    payload: &[u8],
    desc: &[KeyOrder],
) -> Result<(), S::Error> {
    // A WITHOUT ROWID table's trees (v0.16): its clustered tree
    // takes its rows through `btree_insert`; a secondary index's
    // entry trades the rowid for the row's key columns.
    #[cfg(feature = "without_rowid")]
    match pager.wr.view_of(root) {
        crate::wr::WrView::Pk(_) => return Ok(()),
        crate::wr::WrView::Sec(i) => {
            let (raw, orders) = pager.wr.sec_payload::<S::Error>(i, payload)?;
            return index_put(pager, root, raw.as_slice(), orders.as_slice(), None, false).await;
        }
        _ => {}
    }
    index_put(pager, root, payload, desc, None, false).await
}

/// `index_insert` without the WITHOUT ROWID translation: `payload`
/// is the tree's own record and `desc` its full comparison order.
#[cfg(feature = "indexes")]
pub async fn index_insert_core<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    payload: &[u8],
    desc: &[KeyOrder],
) -> Result<(), S::Error> {
    index_put(pager, root, payload, desc, None, false).await
}

/// Store the record `payload` in the index rooted at `root`. With
/// `key`, an entry agreeing on that many leading fields is replaced (a
/// WITHOUT ROWID row at its primary key). `bulk`: the next of a run of
/// entries in key order (the pin's `BTREE_BULKLOAD`: pages are filled, not
/// evened out).
#[cfg(feature = "indexes")]
pub(crate) async fn index_put<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    payload: &[u8],
    desc: &[KeyOrder],
    key: Option<usize>,
    bulk: bool,
) -> Result<(), S::Error> {
    let usable = pager.usable() as usize;
    let mut probe = decode_index_entry::<S::Error>(payload, entry_fields(pager, root, desc))?;
    if let Some(n) = key {
        probe.values.truncate(n);
    }
    let mut path = AVec::new();
    let (page, pos, hit) = find_entry(pager, root, &probe, desc, &mut path).await?;
    if hit && key.is_none() {
        return Err(Error::Schema {
            kind: SchemaKind::DuplicateRowid,
        });
    }
    #[cfg(feature = "utf16")]
    let conv = stored_record::<S::Error>(pager.text_enc(), payload)?;
    #[cfg(feature = "utf16")]
    let payload = conv.as_ref().map_or(payload, |c| c.as_slice());
    #[cfg(feature = "sql")]
    if hit {
        let idx = pager.load(page).await?;
        let d = pager.frame_data(idx);
        let h = head::<S::Error>(d, page)?;
        let at = cell_ptr::<S::Error>(d, &h, pos, page)?;
        let l = index_cell_layout::<S::Error>(d, at, usable, page, !h.is_leaf())?;
        if l.payload_len == payload.len() {
            let off = at + l.payload_off;
            return overwrite(pager, page, off, l.local_len, l.overflow, payload).await;
        }
    }
    let mut cell = AVec::new();
    encode_varint(payload.len() as u64, &mut cell);
    let local = index_local(usable, payload.len());
    fill_cell(pager, &mut cell, payload, local).await?;
    place(pager, path, page, pos, hit, cell, bulk).await
}

/// Delete the entry whose full key is `payload` (key columns +
/// rowid) from the index rooted at `root`. Returns whether an
/// entry was present.
#[cfg(feature = "indexes")]
pub async fn index_delete<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    payload: &[u8],
    desc: &[KeyOrder],
) -> Result<bool, S::Error> {
    // A WITHOUT ROWID table's trees (v0.16; see `index_insert`).
    #[cfg(feature = "without_rowid")]
    match pager.wr.view_of(root) {
        crate::wr::WrView::Pk(_) => return Ok(true),
        crate::wr::WrView::Sec(i) => {
            let (raw, orders) = pager.wr.sec_payload::<S::Error>(i, payload)?;
            return index_delete_core(pager, root, raw.as_slice(), orders.as_slice()).await;
        }
        _ => {}
    }
    index_delete_core(pager, root, payload, desc).await
}

/// `index_delete` without the WITHOUT ROWID translation. An entry on
/// an interior page is replaced by the one before it, the last of the
/// subtree to its left, which leaves its leaf.
#[cfg(feature = "indexes")]
pub async fn index_delete_core<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    payload: &[u8],
    desc: &[KeyOrder],
) -> Result<bool, S::Error> {
    let usable = pager.usable() as usize;
    let target = decode_index_entry::<S::Error>(payload, entry_fields(pager, root, desc))?;
    let mut path = AVec::new();
    let (page, pos, hit) = find_entry(pager, root, &target, desc, &mut path).await?;
    if !hit {
        return Ok(false);
    }
    let bad = || Error::CorruptPage { page: page.into() };
    let mut inner = Node::load(pager, page).await?;
    let kind = inner.buf().kind();
    if kind & LEAF != 0 {
        take_out(pager, path, page, pos).await?;
        return Ok(true);
    }

    // ---- down to the entry before it ----
    let depth = path.len();
    path.push((page, pos));
    let (at, len) = inner.buf().cell(pos).ok_or_else(bad)?;
    let child = be_u32(inner.d.as_slice(), at);
    let mut leaf = Node::load(pager, child).await?;
    while leaf.buf().kind() & LEAF == 0 {
        if path.len() > MAX_DEPTH {
            return Err(bad());
        }
        path.push((leaf.page, leaf.buf().ncell()));
        let next = leaf.buf().right();
        leaf = Node::load(pager, next).await?;
    }

    // ---- which takes its place ----
    if let Some((first, n)) = cell_chain(kind, usable, &inner.d.as_slice()[at..at + len]) {
        free_chain(pager, first, n).await?;
    }
    inner.remove(pos).ok_or_else(bad)?;
    let last = leaf.buf().ncell().checked_sub(1).ok_or_else(bad)?;
    let (at, len) = leaf.buf().cell(last).ok_or_else(bad)?;
    let mut cell = AVec::new();
    cell.extend_from_slice(&child.to_be_bytes());
    cell.extend_from_slice(&leaf.d.as_slice()[at..at + len]);
    let n = cell_len(kind, usable, cell.as_slice()).ok_or_else(bad)?;
    cell.truncate(n);
    inner.put(pos, cell).ok_or_else(bad)?;
    leaf.remove(last).ok_or_else(bad)?;

    // ---- the leaf is balanced first, then the interior page ----
    if let Some(inner) = balance(pager, &mut path, leaf, Some((depth, inner)), false).await? {
        path.truncate(depth);
        balance(pager, &mut path, inner, None, false).await?;
    }
    Ok(true)
}

// ----------------------------------------------------------------
// Whole trees
// ----------------------------------------------------------------

/// Free every page of the tree rooted at `root` in the pin's order
/// (`clearDatabasePage`: each cell's subtree, then its overflow chain,
/// then the right subtree, then the page). The root goes too when `drop`;
/// otherwise it is left an empty leaf. How many rows or entries it held.
#[cfg(any(feature = "write", feature = "indexes"))]
pub async fn clear_tree<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    drop: bool,
) -> Result<i64, S::Error> {
    let usable = pager.usable() as usize;
    // Each page on the way down and the next of its cells to clear.
    let mut stack: Path = AVec::new();
    stack.push((root, 0));
    let mut seen = 0;
    let mut held = 0;
    while let Some((page, i)) = stack.pop() {
        let bad = || Error::CorruptPage { page: page.into() };
        let idx = pager.load(page).await?;
        head::<S::Error>(pager.frame_data(idx), page)?;
        let b = frame_buf(pager, idx, page);
        let (n, kind) = (b.ncell(), b.kind());
        let leaf = kind & LEAF != 0;
        // An interior page's cell goes once its subtree has.
        let done = if leaf { Some(i) } else { i.checked_sub(1) };
        let mut chain = None;
        if let Some(c) = done.filter(|c| *c < n) {
            let (at, len) = b.cell(c).ok_or_else(bad)?;
            chain = cell_chain(kind, usable, &b.d[at..at + len]);
            held += i64::from(kind != KIND_INTERIOR_TABLE);
        }
        if i < n + usize::from(!leaf) {
            stack.push((page, i + 1));
            if !leaf {
                let child = if i < n {
                    be_u32(b.d, b.cell(i).ok_or_else(bad)?.0)
                } else {
                    b.right()
                };
                seen += 1;
                if stack.len() > MAX_DEPTH || seen > pager.page_count() {
                    return Err(bad());
                }
                stack.push((child, 0));
            }
        } else if drop || page != root {
            pager.free_page(page).await?;
        } else {
            let idx = pager.dirty_page(page).await?;
            frame_buf(pager, idx, page).zero(kind | LEAF);
        }
        if let Some((first, n)) = chain {
            free_chain(pager, first, n).await?;
        }
    }
    Ok(held)
}

/// Make `page`, writable or just allocated, an empty leaf of `kind`.
async fn create_root<S: Storage>(
    pager: &mut Pager<S>,
    page: u32,
    kind: u8,
) -> Result<(), S::Error> {
    // `dirty_page`, not `load`: the page must be journaled and in the
    // commit's write set even when it already exists.
    let idx = pager.dirty_page(page).await?;
    frame_buf(pager, idx, page).zero(kind);
    Ok(())
}

/// Make `page` an empty table leaf: a new table's root.
pub async fn create_empty_root<S: Storage>(
    pager: &mut Pager<S>,
    page: u32,
) -> Result<(), S::Error> {
    create_root(pager, page, KIND_LEAF_TABLE).await
}

/// Make `page` an empty index leaf: a new index's root.
#[cfg(feature = "indexes")]
pub async fn create_empty_index_root<S: Storage>(
    pager: &mut Pager<S>,
    page: u32,
) -> Result<(), S::Error> {
    create_root(pager, page, KIND_LEAF_INDEX).await
}
