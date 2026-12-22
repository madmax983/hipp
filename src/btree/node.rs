//! One B-tree page edited in place, byte for byte as the pin edits it:
//! `btree.c`'s `freeSpace`, `allocateSpace`, `pageFindSlot`,
//! `defragmentPage`, `insertCell`, `dropCell`, `rebuildPage` and
//! `editPage`.
//!
//! The bytes a page does not use (the gap, freeblock bodies) are left as
//! the pin leaves them, so a whole file can be compared with the pin's.
//! Everything read from the page is untrusted: a method answers `None`
//! for a page that is not well formed, and the caller reports it as
//! `CorruptPage`.

use super::{
    KIND_INTERIOR_TABLE, KIND_LEAF_TABLE, content_code, copy_bytes, index_local, table_leaf_local,
};
use crate::arena::AVec;
use crate::pager::{be_u16, be_u32, put_be_u16, put_be_u32};
use crate::record::decode_varint;

/// The bit of a page kind set on leaves.
pub(super) const LEAF: u8 = 8;

/// Whether `kind` is a table (integer key) page. Without index code no
/// other page is written, so the other branches fold away.
pub(super) fn is_table(kind: u8) -> bool {
    !cfg!(any(feature = "indexes", feature = "write"))
        || kind == KIND_LEAF_TABLE
        || kind == KIND_INTERIOR_TABLE
}

fn get2(d: &[u8], at: usize) -> Option<usize> {
    let b = d.get(at..at.checked_add(2)?)?;
    Some(usize::from(be_u16(b, 0)))
}

fn put2(d: &mut [u8], at: usize, v: usize) -> Option<()> {
    let b = d.get_mut(at..at.checked_add(2)?)?;
    put_be_u16(b, 0, content_code(v));
    Some(())
}

/// The bytes the cell at the start of `c` takes on a page of `kind`: at
/// least 4, so that its space can hold a freeblock.
pub(super) fn cell_len(kind: u8, usable: usize, c: &[u8]) -> Option<usize> {
    let leaf = kind & LEAF != 0;
    let mut n = if leaf { 0 } else { 4 };
    let (plen, k) = decode_varint::<()>(c.get(n..)?).ok()?;
    n += k;
    if is_table(kind) {
        if !leaf {
            return Some(n);
        }
        n += decode_varint::<()>(c.get(n..)?).ok()?.1;
    }
    let plen = usize::try_from(plen).ok()?;
    let local = if is_table(kind) {
        table_leaf_local(usable, plen)
    } else {
        index_local(usable, plen)
    };
    n += local;
    if plen > local {
        n += 4;
    }
    let n = n.max(4);
    (n <= c.len()).then_some(n)
}

/// The overflow chain of the cell at the start of `c`: its first page and
/// its length in pages. `None` when the payload is all on the page.
pub(super) fn cell_chain(kind: u8, usable: usize, c: &[u8]) -> Option<(u32, usize)> {
    if kind == KIND_INTERIOR_TABLE {
        return None;
    }
    let len = cell_len(kind, usable, c)?;
    let at = if kind & LEAF != 0 { 0 } else { 4 };
    let plen = usize::try_from(decode_varint::<()>(c.get(at..)?).ok()?.0).ok()?;
    let local = if is_table(kind) {
        table_leaf_local(usable, plen)
    } else {
        index_local(usable, plen)
    };
    (plen > local).then(|| (be_u32(c, len - 4), (plen - local).div_ceil(usable - 4)))
}

/// A cell of a balance: where its bytes are (`src` indexes the balance's
/// buffers, the first of which are the old sibling pages).
#[derive(Clone, Copy)]
pub(super) struct CellRef {
    pub src: usize,
    pub at: usize,
    pub len: usize,
}

/// The cells being balanced.
pub(super) struct Cells {
    pub bufs: AVec<AVec<u8>>,
    pub refs: AVec<CellRef>,
}

impl Cells {
    pub fn get(&self, i: usize) -> Option<&[u8]> {
        let r = self.refs.as_slice().get(i)?;
        self.bufs
            .as_slice()
            .get(r.src)?
            .as_slice()
            .get(r.at..r.at + r.len)
    }
}

/// A page image under edit.
pub(super) struct PageBuf<'a> {
    pub d: &'a mut [u8],
    /// Where the page header starts: 100 on page 1, else 0.
    pub hdr: usize,
    pub usable: usize,
    /// `PRAGMA secure_delete` is ON or FAST: freed bytes are zeroed.
    pub secure: bool,
}

impl PageBuf<'_> {
    pub fn kind(&self) -> u8 {
        self.d[self.hdr]
    }
    pub fn ncell(&self) -> usize {
        usize::from(be_u16(self.d, self.hdr + 3))
    }
    /// Where the cell pointer array starts.
    pub fn ptrs(&self) -> usize {
        self.hdr + if self.kind() & LEAF != 0 { 8 } else { 12 }
    }
    /// Where the cell content starts (0 is stored for 65536).
    fn top(&self) -> usize {
        match usize::from(be_u16(self.d, self.hdr + 5)) {
            0 => 65536,
            t => t,
        }
    }
    pub fn right(&self) -> u32 {
        be_u32(self.d, self.hdr + 8)
    }
    pub fn set_right(&mut self, page: u32) {
        put_be_u32(self.d, self.hdr + 8, page);
    }

    /// Where cell `i` is and how long it is.
    pub fn cell(&self, i: usize) -> Option<(usize, usize)> {
        if i >= self.ncell() {
            return None;
        }
        let at = get2(self.d, self.ptrs() + 2 * i)?;
        let c = self.d.get(at..self.usable)?;
        Some((at, cell_len(self.kind(), self.usable, c)?))
    }

    /// Make the page an empty one of `kind` (the pin's `zeroPage`): the
    /// header only, whatever the rest holds.
    pub fn zero(&mut self, kind: u8) {
        if self.secure {
            self.d[self.hdr..self.usable].fill(0);
        }
        self.d[self.hdr] = kind;
        self.d[self.hdr + 1..self.hdr + 5].fill(0);
        put_be_u16(self.d, self.hdr + 5, content_code(self.usable));
        self.d[self.hdr + 7] = 0;
    }

    /// The page's free bytes (`btreeComputeFreeSpace`): the gap, the
    /// fragments and every freeblock.
    pub fn free(&self) -> Option<usize> {
        let top = self.top();
        let first = self.ptrs() + 2 * self.ncell();
        let mut free = usize::from(self.d[self.hdr + 7]) + top;
        let mut pc = get2(self.d, self.hdr + 1)?;
        if pc > 0 {
            if pc < top {
                return None;
            }
            loop {
                if pc + 4 > self.usable {
                    return None;
                }
                let next = get2(self.d, pc)?;
                let size = get2(self.d, pc + 2)?;
                if size < 4 {
                    return None;
                }
                free += size;
                if next <= pc + size + 3 {
                    if next > 0 || pc + size > self.usable {
                        return None;
                    }
                    break;
                }
                pc = next;
            }
        }
        if free > self.usable {
            return None;
        }
        free.checked_sub(first)
    }

    /// Give `start..start + size` back to the page (`freeSpace`): merged
    /// with the freeblocks beside it, or added to the gap.
    pub fn release(&mut self, mut start: usize, size: usize) -> Option<()> {
        let (hdr, usable) = (self.hdr, self.usable);
        let mut end = start + size;
        let mut ptr = hdr + 1;
        let mut next = get2(self.d, ptr)?;
        if end > usable || size < 4 {
            return None;
        }
        if next != 0 {
            while next < start {
                if next <= ptr {
                    if next == 0 {
                        break;
                    }
                    return None;
                }
                ptr = next;
                next = get2(self.d, ptr)?;
            }
            if next > usable - 4 {
                return None;
            }
            let mut frag = 0;
            if next != 0 && end + 3 >= next {
                frag = next.checked_sub(end)?;
                end = next + get2(self.d, next + 2)?;
                if end > usable {
                    return None;
                }
                next = get2(self.d, next)?;
            }
            if ptr > hdr + 1 {
                let ptr_end = ptr + get2(self.d, ptr + 2)?;
                if ptr_end + 3 >= start {
                    frag += start.checked_sub(ptr_end)?;
                    start = ptr;
                }
            }
            self.d[hdr + 7] = self.d[hdr + 7].checked_sub(u8::try_from(frag).ok()?)?;
        }
        let top = usize::from(be_u16(self.d, hdr + 5));
        if self.secure {
            self.d.get_mut(start..end)?.fill(0);
        }
        if start <= top {
            if start < top || ptr != hdr + 1 {
                return None;
            }
            put2(self.d, hdr + 1, next)?;
            put2(self.d, hdr + 5, end)
        } else {
            // A block merged into the one before it keeps that one's
            // place in the chain (`start == ptr`), and the first write
            // is then overwritten by the second, as on the pin.
            put2(self.d, ptr, start)?;
            put2(self.d, start, next)?;
            put2(self.d, start + 2, end - start)
        }
    }

    /// Take `n` bytes from the first freeblock big enough
    /// (`pageFindSlot`). `Some(None)`: no freeblock serves.
    #[cfg(any(feature = "write", feature = "indexes"))]
    #[allow(clippy::option_option)]
    fn find_slot(&mut self, n: usize) -> Option<Option<usize>> {
        let hdr = self.hdr;
        let mut iaddr = hdr + 1;
        let mut pc = get2(self.d, iaddr)?;
        let maxpc = self.usable.checked_sub(n)?;
        while pc <= maxpc {
            let size = get2(self.d, pc + 2)?;
            if let Some(x) = size.checked_sub(n) {
                if x < 4 {
                    if self.d[hdr + 7] > 57 {
                        return Some(None);
                    }
                    self.d.copy_within(pc..pc + 2, iaddr);
                    self.d[hdr + 7] += x as u8;
                    return Some(Some(pc));
                }
                if x + pc > maxpc {
                    return None;
                }
                put2(self.d, pc + 2, x)?;
                return Some(Some(pc + x));
            }
            iaddr = pc;
            pc = get2(self.d, pc)?;
            if pc <= iaddr {
                return if pc == 0 { Some(None) } else { None };
            }
        }
        (pc + 4 <= self.usable).then_some(None)
    }

    /// Find `n` bytes for a new cell and its pointer (`allocateSpace`):
    /// a freeblock, else the top of the gap, defragmenting when the gap
    /// is too small. The caller checked `free`.
    fn allocate(&mut self, n: usize, free: usize) -> Option<usize> {
        let hdr = self.hdr;
        let gap = self.ptrs() + 2 * self.ncell();
        let mut top = self.top();
        if gap > top || top > self.usable {
            return None;
        }
        // The smallest build deletes nothing, so its pages have next to no
        // freeblocks: it defragments one, and lays a balanced page out
        // whole (`edit`). Its files hold the same cells on the same pages.
        #[cfg(any(feature = "write", feature = "indexes"))]
        if get2(self.d, hdr + 1)? != 0
            && gap + 2 <= top
            && let Some(at) = self.find_slot(n)?
        {
            return (at > gap).then_some(at);
        }
        if gap + 2 + n > top {
            self.defragment(Some(free.checked_sub(2 + n)?.min(4)), free)?;
            top = self.top();
            if gap + 2 + n > top {
                return None;
            }
        }
        top -= n;
        put2(self.d, hdr + 5, top)?;
        Some(top)
    }

    /// Move the free space into the gap (`defragmentPage`). With at most
    /// `max_frag` fragmented bytes and one or two freeblocks, the cells
    /// above them slide up; otherwise (always for `None`) every cell is
    /// laid out again from the page end, in pointer order.
    pub fn defragment(&mut self, max_frag: Option<usize>, free: usize) -> Option<()> {
        let (hdr, usable, ptrs, n) = (self.hdr, self.usable, self.ptrs(), self.ncell());
        let first = ptrs + 2 * n;
        #[cfg(not(any(feature = "write", feature = "indexes")))]
        let (brk, _) = (None, max_frag);
        #[cfg(any(feature = "write", feature = "indexes"))]
        let mut brk = None;
        #[cfg(any(feature = "write", feature = "indexes"))]
        if max_frag.is_some_and(|m| usize::from(self.d[hdr + 7]) <= m) {
            brk = self.slide(ptrs, n)?;
        }
        let brk = if let Some(b) = brk {
            b
        } else {
            let mut b = usable;
            let start = self.top();
            let src = copy_bytes(self.d.get(..usable)?);
            for i in 0..n {
                let at = ptrs + 2 * i;
                let pc = get2(self.d, at)?;
                let c = src.as_slice().get(pc..)?;
                let size = cell_len(self.kind(), usable, c)?;
                b = b.checked_sub(size)?;
                if b < start || b < first {
                    return None;
                }
                put2(self.d, at, b)?;
                self.d[b..b + size].copy_from_slice(&c[..size]);
            }
            self.d[hdr + 7] = 0;
            b
        };
        if usize::from(self.d[hdr + 7]) + brk.checked_sub(first)? != free {
            return None;
        }
        put2(self.d, hdr + 5, brk)?;
        put2(self.d, hdr + 1, 0)?;
        self.d.get_mut(first..brk)?.fill(0);
        Some(())
    }

    /// `defragment`'s quick way: the new content start, or `Some(None)`
    /// when the page has no freeblock or more than two.
    #[cfg(any(feature = "write", feature = "indexes"))]
    #[allow(clippy::option_option)]
    fn slide(&mut self, ptrs: usize, n: usize) -> Option<Option<usize>> {
        let usable = self.usable;
        let f1 = get2(self.d, self.hdr + 1)?;
        if f1 == 0 {
            return Some(None);
        }
        let f2 = get2(self.d, f1)?;
        if f2 != 0 && get2(self.d, f2)? != 0 {
            return Some(None);
        }
        let mut sz = get2(self.d, f1 + 2)?;
        let mut sz2 = 0;
        let top = self.top();
        if top >= f1 || f1 + sz > usable {
            return None;
        }
        if f2 != 0 {
            sz2 = get2(self.d, f2 + 2)?;
            if f1 + sz > f2 || f2 + sz2 > usable {
                return None;
            }
            self.d.copy_within(f1 + sz..f2, f1 + sz + sz2);
            sz += sz2;
        }
        self.d.copy_within(top..f1, top + sz);
        for i in 0..n {
            let at = ptrs + 2 * i;
            let pc = get2(self.d, at)?;
            if pc < f1 {
                put2(self.d, at, pc + sz)?;
            } else if pc < f2 {
                put2(self.d, at, pc + sz2)?;
            }
        }
        Some(Some(top + sz))
    }

    /// Insert `cell`, which fits (`free` is the page's), as cell `i`
    /// (`insertCell`).
    pub fn insert(&mut self, i: usize, cell: &[u8], free: usize) -> Option<()> {
        let n = self.ncell();
        let at = self.allocate(cell.len(), free)?;
        let ptrs = self.ptrs();
        if i > n || at < ptrs + 2 * (n + 1) {
            return None;
        }
        self.d.get_mut(at..at + cell.len())?.copy_from_slice(cell);
        self.d
            .copy_within(ptrs + 2 * i..ptrs + 2 * n, ptrs + 2 * i + 2);
        put2(self.d, ptrs + 2 * i, at)?;
        put2(self.d, self.hdr + 3, n + 1)
    }

    /// Remove cell `i` (`dropCell`).
    pub fn remove(&mut self, i: usize) -> Option<()> {
        let (at, len) = self.cell(i)?;
        self.release(at, len)?;
        let n = self.ncell() - 1;
        if n == 0 {
            self.d[self.hdr + 1..self.hdr + 5].fill(0);
            self.d[self.hdr + 7] = 0;
            put2(self.d, self.hdr + 5, self.usable)
        } else {
            let p = self.ptrs() + 2 * i;
            self.d.copy_within(p + 2..p + 2 + 2 * (n - i), p);
            put2(self.d, self.hdr + 3, n)
        }
    }

    /// Lay out `cells[first..first + n]` as the whole page
    /// (`rebuildPage`). A cell of this page is read from the balance's
    /// copy of it.
    pub fn rebuild(&mut self, cells: &Cells, first: usize, n: usize) -> Option<()> {
        let mut top = self.usable;
        let mut p = self.ptrs();
        for i in first..first + n {
            let c = cells.get(i)?;
            top = top.checked_sub(c.len())?;
            put2(self.d, p, top)?;
            p += 2;
            if top < p {
                return None;
            }
            self.d[top..top + c.len()].copy_from_slice(c);
        }
        let hdr = self.hdr;
        put2(self.d, hdr + 1, 0)?;
        put2(self.d, hdr + 3, n)?;
        self.d[hdr + 7] = 0;
        put2(self.d, hdr + 5, top)
    }

    /// Release the cells `from..to` that are on this page, old sibling
    /// `me` (`pageFreeArray`): neighbours are joined first, in batches of
    /// ten. How many there were.
    #[cfg(any(feature = "write", feature = "indexes"))]
    fn free_array(&mut self, cells: &Cells, me: usize, from: usize, to: usize) -> Option<usize> {
        let mut runs = [(0usize, 0usize); 10];
        let (mut nrun, mut count) = (0, 0);
        for r in cells.refs.as_slice().get(from..to)? {
            if r.src != me {
                continue;
            }
            let end = r.at + r.len;
            let mut joined = false;
            for run in &mut runs[..nrun] {
                if run.0 == end {
                    run.0 = r.at;
                    joined = true;
                } else if run.1 == r.at {
                    run.1 = end;
                    joined = true;
                }
                if joined {
                    break;
                }
            }
            if !joined {
                if nrun == runs.len() {
                    for (a, b) in runs {
                        self.release(a, b - a)?;
                    }
                    nrun = 0;
                }
                runs[nrun] = (r.at, end);
                nrun += 1;
            }
            count += 1;
        }
        for (a, b) in &runs[..nrun] {
            self.release(*a, b - a)?;
        }
        Some(count)
    }

    /// Add the cells `from..from + n` with their pointers at `p`
    /// (`pageInsertArray`). `Some(false)`: the page is out of room.
    #[cfg(any(feature = "write", feature = "indexes"))]
    fn insert_array(
        &mut self,
        cells: &Cells,
        begin: usize,
        top: &mut usize,
        mut p: usize,
        from: usize,
        n: usize,
    ) -> Option<bool> {
        for i in from..from + n {
            let c = cells.get(i)?;
            let slot = if get2(self.d, self.hdr + 1)? == 0 {
                None
            } else {
                self.find_slot(c.len())?
            };
            let at = if let Some(s) = slot {
                s
            } else {
                if *top - begin < c.len() {
                    return Some(false);
                }
                *top -= c.len();
                *top
            };
            self.d.get_mut(at..at + c.len())?.copy_from_slice(c);
            put2(self.d, p, at)?;
            p += 2;
        }
        Some(true)
    }

    /// Turn this page, old sibling `me` holding `cells[old..]` (its
    /// overflow cells `ovfl` among them), into one holding
    /// `cells[new..new + n]` (`editPage`), or rebuild it when the edit
    /// does not fit.
    pub fn edit(
        &mut self,
        cells: &Cells,
        me: usize,
        old: usize,
        new: usize,
        n: usize,
        ovfl: &[usize],
    ) -> Option<()> {
        #[cfg(not(any(feature = "write", feature = "indexes")))]
        let _ = (me, old, ovfl);
        #[cfg(any(feature = "write", feature = "indexes"))]
        if self.try_edit(cells, me, old, new, n, ovfl)? {
            return Some(());
        }
        if n == 0 {
            return None;
        }
        self.rebuild(cells, new, n)
    }

    #[cfg(any(feature = "write", feature = "indexes"))]
    fn try_edit(
        &mut self,
        cells: &Cells,
        me: usize,
        old: usize,
        new: usize,
        n: usize,
        ovfl: &[usize],
    ) -> Option<bool> {
        let ptrs = self.ptrs();
        let begin = ptrs + 2 * n;
        let mut have = self.ncell();
        let old_end = old + have + ovfl.len();
        let new_end = new + n;
        if old < new {
            let k = self.free_array(cells, me, old, new)?;
            // The pin moves `have` pointers, not only those that stay.
            let end = (ptrs + 2 * (k + have)).min(self.usable);
            self.d.copy_within(ptrs + 2 * k..end, ptrs);
            have = have.checked_sub(k)?;
        }
        if new_end < old_end {
            have = have.checked_sub(self.free_array(cells, me, new_end, old_end)?)?;
        }
        let mut top = usize::from(be_u16(self.d, self.hdr + 5));
        if top < begin || top > self.usable {
            return Some(false);
        }
        if new < old {
            let add = n.min(old - new);
            self.d.get(ptrs..ptrs + 2 * (add + have))?;
            self.d.copy_within(ptrs..ptrs + 2 * have, ptrs + 2 * add);
            if !self.insert_array(cells, begin, &mut top, ptrs, new, add)? {
                return Some(false);
            }
            have += add;
        }
        for o in ovfl {
            let Some(i) = (old + o).checked_sub(new).filter(|i| *i < n) else {
                continue;
            };
            let p = ptrs + 2 * i;
            if have > i {
                self.d.get(p..ptrs + 2 * have + 2)?;
                self.d.copy_within(p..ptrs + 2 * have, p + 2);
            }
            have += 1;
            if !self.insert_array(cells, begin, &mut top, p, i + new, 1)? {
                return Some(false);
            }
        }
        let rest = n.checked_sub(have)?;
        if !self.insert_array(cells, begin, &mut top, ptrs + 2 * have, new + have, rest)? {
            return Some(false);
        }
        put2(self.d, self.hdr + 3, n)?;
        put2(self.d, self.hdr + 5, top)?;
        Some(true)
    }
}

/// Copy the node on `from` onto `to` (`copyNodeContent`), whose header
/// may sit elsewhere (page 1). What `to` holds between the pointers and
/// the content stays.
pub(super) fn copy_node(from: &PageBuf<'_>, to: &mut PageBuf<'_>) -> Option<()> {
    let top = usize::from(be_u16(from.d, from.hdr + 5));
    let u = from.usable;
    to.d.get_mut(top..u)?.copy_from_slice(from.d.get(top..u)?);
    // As the pin: the length counts from the page start, so a copy of
    // page 1 carries 100 bytes more than the pointers.
    let len = from.ptrs() + 2 * from.ncell();
    to.d.get_mut(to.hdr..to.hdr + len)?
        .copy_from_slice(from.d.get(from.hdr..from.hdr + len)?);
    Some(())
}

#[cfg(all(test, feature = "indexes"))]
mod tests {
    //! The page arithmetic on hand-built leaves: a corrupt header or
    //! freeblock chain is `None`, never a panic or an out-of-bounds write.
    use super::super::KIND_LEAF_INDEX;
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    const U: usize = 512;

    /// An index leaf with `ncell` pointers and its content at `top`.
    fn leaf(ncell: u16, top: u16, first_free: u16, frag: u8) -> Vec<u8> {
        let mut p = vec![0u8; U];
        p[0] = KIND_LEAF_INDEX;
        put_be_u16(&mut p, 1, first_free);
        put_be_u16(&mut p, 3, ncell);
        put_be_u16(&mut p, 5, top);
        p[7] = frag;
        p
    }

    fn buf(d: &mut [u8]) -> PageBuf<'_> {
        PageBuf {
            d,
            hdr: 0,
            usable: U,
            secure: false,
        }
    }

    fn free(mut p: Vec<u8>) -> Option<usize> {
        buf(&mut p).free()
    }

    #[test]
    fn free_space_counts_gap_fragments_and_freeblocks() {
        assert_eq!(free(leaf(0, U as u16, 0, 0)), Some(U - 8));
        // One freeblock of 10 at 400, three fragments, content at 300.
        let mut p = leaf(1, 300, 400, 3);
        put_be_u16(&mut p, 8, 300);
        put_be_u16(&mut p, 402, 10);
        assert_eq!(free(p), Some(300 - 10 + 3 + 10));
    }

    #[test]
    fn corrupt_free_space_is_refused() {
        // A freeblock below the content, and one past the page end.
        assert_eq!(free(leaf(0, 300, 200, 0)), None);
        assert_eq!(free(leaf(0, 300, 510, 0)), None);
        // A freeblock smaller than 4 bytes.
        let mut p = leaf(0, 300, 400, 0);
        put_be_u16(&mut p, 402, 2);
        assert_eq!(free(p), None);
        // A chain that points backwards.
        let mut p = leaf(0, 300, 400, 0);
        put_be_u16(&mut p, 400, 350);
        put_be_u16(&mut p, 402, 4);
        assert_eq!(free(p), None);
        // A pointer array running into the content.
        assert_eq!(free(leaf(200, 300, 0, 0)), None);
    }

    #[test]
    fn allocation_takes_the_top_of_the_gap() {
        let mut p = leaf(0, U as u16, 0, 0);
        assert_eq!(buf(&mut p).allocate(20, U - 8), Some(U - 20));
        assert_eq!(usize::from(be_u16(&p, 5)), U - 20);
    }

    #[test]
    fn corrupt_freeblock_chains_are_refused_on_allocation() {
        // A freeblock whose tail runs past the page end.
        let mut p = leaf(0, 300, 400, 0);
        put_be_u16(&mut p, 402, 200);
        assert_eq!(buf(&mut p).allocate(20, 400), None);
        // A chain that loops back.
        let mut p = leaf(0, 300, 400, 0);
        put_be_u16(&mut p, 400, 300);
        put_be_u16(&mut p, 402, 4);
        assert_eq!(buf(&mut p).allocate(20, 400), None);
        // A defragment whose free space disagrees with the page.
        let mut p = leaf(0, 20, 0, 0);
        assert_eq!(buf(&mut p).allocate(20, 100), None);
    }

    /// An index leaf cell holding `n` bytes of record.
    fn cell(n: usize, fill: u8) -> Vec<u8> {
        let mut c = vec![fill; 1 + n];
        c[0] = n as u8;
        while c.len() < 4 {
            c.push(0);
        }
        c
    }

    fn cells(p: &mut [u8]) -> Vec<Vec<u8>> {
        let b = buf(p);
        (0..b.ncell())
            .map(|i| {
                let (at, len) = b.cell(i).unwrap();
                b.d[at..at + len].to_vec()
            })
            .collect()
    }

    /// Cells in and out at random against a plain list: the same cells
    /// come back, and the free space is always what they leave.
    #[test]
    fn edits_keep_every_other_cell() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        let mut p = leaf(0, U as u16, 0, 0);
        let mut model: Vec<Vec<u8>> = Vec::new();
        for round in 0..if cfg!(miri) { 200 } else { 20_000 } {
            let room = buf(&mut p).free().unwrap();
            let c = cell(rnd(60), round as u8);
            if c.len() + 2 <= room && rnd(5) < 3 {
                let i = rnd(model.len() + 1);
                buf(&mut p).insert(i, &c, room).unwrap();
                model.insert(i, c);
            } else if !model.is_empty() {
                let i = rnd(model.len());
                buf(&mut p).remove(i).unwrap();
                model.remove(i);
            }
            assert_eq!(cells(&mut p), model);
            let held: usize = model.iter().map(|c| c.len() + 2).sum();
            assert_eq!(buf(&mut p).free(), Some(U - 8 - held));
        }
    }
}
