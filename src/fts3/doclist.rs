//! Doclists and position lists (`fts3.c`): how the segments store
//! them, and the merges a query makes of them.
//!
//! A doclist is, per row, the docid (a varint delta, from the row
//! before) and a position list: varint `position delta + 2`, `0x01
//! <column>` before each column but the first, `0x00` at its end.

use crate::arena::AVec;

/// A structure that cannot be read (`SQLITE_CORRUPT_VTAB`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Corrupt;

/// `sqlite3Fts3PutVarint`: little-endian base 128.
pub fn put_varint(out: &mut AVec<u8>, v: i64) {
    let mut v = v as u64;
    while v > 0x7f {
        out.push((v & 0x7f) as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// `sqlite3Fts3VarintLen`.
#[must_use]
pub const fn varint_len(v: i64) -> usize {
    let mut v = v as u64;
    let mut n = 1;
    while v > 0x7f {
        v >>= 7;
        n += 1;
    }
    n
}

/// `sqlite3Fts3GetVarintBounded`: the varint at `a[*i..]` (bytes past
/// the end read as 0, and `*i` can move past it).
pub fn get_varint(a: &[u8], i: &mut usize) -> i64 {
    let mut v = 0u64;
    let mut shift = 0;
    while shift <= 63 {
        let c = a.get(*i).copied().unwrap_or(0);
        *i += 1;
        v = v.wrapping_add(u64::from(c & 0x7f) << shift);
        if c & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    v as i64
}

/// `fts3GetVarint32`, checked: a length or count.
///
/// # Errors
/// A value past the end of `a` or above `i32::MAX`.
pub fn get_len(a: &[u8], i: &mut usize) -> Result<usize, Corrupt> {
    let v = get_varint(a, i);
    if *i > a.len() || !(0..=i64::from(i32::MAX)).contains(&v) {
        return Err(Corrupt);
    }
    Ok(v as usize)
}

/// A position: the column above, the token offset below.
#[must_use]
pub const fn pos(col: i64, off: i64) -> i64 {
    col << 32 | off
}

/// The index past the position list that starts at `a[i]`
/// (`fts3PoslistCopy`).
///
/// # Errors
/// A list with no end.
pub fn skip_poslist(a: &[u8], mut i: usize) -> Result<usize, Corrupt> {
    let mut c = 0;
    loop {
        let b = *a.get(i).ok_or(Corrupt)?;
        i += 1;
        if b | c == 0 {
            return Ok(i);
        }
        c = b & 0x80;
    }
}

/// The positions of position list `a`, in order.
///
/// # Errors
/// A malformed list.
pub fn decode_poslist(a: &[u8]) -> Result<AVec<i64>, Corrupt> {
    let mut out = AVec::new();
    let (mut i, mut col, mut off) = (0, 0i64, 0i64);
    loop {
        if i >= a.len() {
            return Err(Corrupt);
        }
        match get_varint(a, &mut i) {
            0 => return Ok(out),
            1 => {
                let c = get_len(a, &mut i)? as i64;
                if c <= col {
                    return Err(Corrupt);
                }
                col = c;
                off = 0;
            }
            v => {
                off += v - 2;
                if v < 0 || off > i64::from(i32::MAX) {
                    return Err(Corrupt);
                }
                out.push(pos(col, off));
            }
        }
    }
}

/// Append position list `ps` (with its end) to `out`.
pub fn encode_poslist(ps: &[i64], out: &mut AVec<u8>) {
    let (mut col, mut prev) = (0, 0);
    for p in ps {
        let (c, off) = (p >> 32, p & 0xffff_ffff);
        if c != col {
            out.push(1);
            put_varint(out, c);
            col = c;
            prev = 0;
        }
        put_varint(out, off - prev + 2);
        prev = off;
    }
    out.push(0);
}

/// A doclist in memory: its docids in order and each one's position
/// list, encoded.
#[derive(Debug, Clone, Default)]
pub struct Rows {
    pub ids: AVec<i64>,
    /// Where each list ends in `buf`.
    ends: AVec<usize>,
    buf: AVec<u8>,
}

impl Rows {
    /// Read doclist `a`; docids run down when `desc`.
    ///
    /// # Errors
    /// A malformed doclist.
    pub fn read(a: &[u8], desc: bool) -> Result<Self, Corrupt> {
        let mut r = Self::default();
        let (mut i, mut id) = (0, 0i64);
        while i < a.len() {
            let d = get_varint(a, &mut i);
            id = if desc && !r.ids.is_empty() {
                id.wrapping_sub(d)
            } else {
                id.wrapping_add(d)
            };
            let e = skip_poslist(a, i)?;
            r.push_raw(id, &a[i..e]);
            i = e;
        }
        Ok(r)
    }

    fn push_raw(&mut self, id: i64, list: &[u8]) {
        self.ids.push(id);
        self.buf.extend_from_slice(list);
        self.ends.push(self.buf.len());
    }

    /// Append row `id` (a row with no positions is not kept).
    pub fn push(&mut self, id: i64, ps: &[i64]) {
        if !ps.is_empty() {
            encode_poslist(ps, &mut self.buf);
            self.ids.push(id);
            self.ends.push(self.buf.len());
        }
    }

    /// Row `i`'s position list, encoded.
    #[must_use]
    pub fn raw(&self, i: usize) -> &[u8] {
        let s = if i == 0 { 0 } else { self.ends[i - 1] };
        &self.buf.as_slice()[s..self.ends[i]]
    }

    /// Row `i`'s positions.
    ///
    /// # Errors
    /// A malformed position list.
    pub fn list(&self, i: usize) -> Result<AVec<i64>, Corrupt> {
        decode_poslist(self.raw(i))
    }

    /// The index of row `id`.
    #[must_use]
    pub fn find(&self, id: i64, desc: bool) -> Option<usize> {
        self.ids
            .as_slice()
            .binary_search_by(|x| order(desc, *x, id))
            .ok()
    }

    /// The rows of `self` or `o`, their positions together
    /// (`fts3DoclistOrMerge`).
    ///
    /// # Errors
    /// A malformed position list.
    pub fn or(&self, o: &Self, desc: bool) -> Result<Self, Corrupt> {
        let mut out = Self::default();
        let (mut i, mut j) = (0, 0);
        loop {
            let c = match (self.ids.as_slice().get(i), o.ids.as_slice().get(j)) {
                (None, None) => return Ok(out),
                (Some(_), None) => core::cmp::Ordering::Less,
                (None, Some(_)) => core::cmp::Ordering::Greater,
                (Some(a), Some(b)) => order(desc, *a, *b),
            };
            if c.is_eq() {
                let (a, b) = (self.list(i)?, o.list(j)?);
                out.push(self.ids[i], union(a.as_slice(), b.as_slice()).as_slice());
            } else if c.is_lt() {
                out.push_raw(self.ids[i], self.raw(i));
            } else {
                out.push_raw(o.ids[j], o.raw(j));
            }
            i += usize::from(c.is_le());
            j += usize::from(c.is_ge());
        }
    }

    /// The rows where a position of `r` is `dist` after one of `self`,
    /// with those positions of `r` (`fts3DoclistPhraseMerge`).
    ///
    /// # Errors
    /// A malformed position list.
    pub fn phrase(&self, r: &Self, dist: i64, desc: bool) -> Result<Self, Corrupt> {
        let mut out = Self::default();
        let (mut i, mut j) = (0, 0);
        while let (Some(a), Some(b)) = (self.ids.as_slice().get(i), r.ids.as_slice().get(j)) {
            let c = order(desc, *a, *b);
            if c.is_eq() {
                let (l, m) = (self.list(i)?, r.list(j)?);
                let hit: AVec<i64> = m
                    .iter()
                    .filter(|p| l.as_slice().binary_search(&(**p - dist)).is_ok())
                    .copied()
                    .collect();
                out.push(*a, hit.as_slice());
            }
            i += usize::from(c.is_le());
            j += usize::from(c.is_ge());
        }
        Ok(out)
    }

    /// Keep the positions in column `col` (any for `None`) that start
    /// it when `first` (`fts3ColumnFilter`, `sqlite3Fts3FirstFilter`).
    ///
    /// # Errors
    /// A malformed position list.
    pub fn filter(self, col: Option<usize>, first: bool) -> Result<Self, Corrupt> {
        if col.is_none() && !first {
            return Ok(self);
        }
        let mut out = Self::default();
        for i in 0..self.ids.len() {
            let keep: AVec<i64> = self
                .list(i)?
                .iter()
                .filter(|p| {
                    col.is_none_or(|c| **p >> 32 == c as i64) && !(first && **p & 0xffff_ffff != 0)
                })
                .copied()
                .collect();
            out.push(self.ids[i], keep.as_slice());
        }
        Ok(out)
    }
}

/// `DOCID_CMP`.
#[must_use]
pub fn order(desc: bool, a: i64, b: i64) -> core::cmp::Ordering {
    if desc { b.cmp(&a) } else { a.cmp(&b) }
}

/// The union of two sorted position lists.
fn union(a: &[i64], b: &[i64]) -> AVec<i64> {
    let mut out = AVec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        let x = a.get(i).copied().unwrap_or(i64::MAX);
        let y = b.get(j).copied().unwrap_or(i64::MAX);
        out.push(x.min(y));
        i += usize::from(x <= y);
        j += usize::from(y <= x);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_round_trip() {
        for v in [0, 1, 127, 128, 300, i64::MAX, -1, i64::MIN] {
            let mut b = AVec::new();
            put_varint(&mut b, v);
            let mut i = 0;
            assert_eq!(get_varint(b.as_slice(), &mut i), v);
            assert_eq!(i, b.len());
        }
    }

    #[test]
    fn position_lists_round_trip() {
        let ps = [3, 9, (2 << 32) | 1, (2 << 32) | 400];
        let mut b = AVec::new();
        encode_poslist(&ps, &mut b);
        assert_eq!(decode_poslist(b.as_slice()).unwrap().as_slice(), &ps);
    }

    /// Damaged bytes are an error or some rows, never a panic.
    #[test]
    fn damaged_doclists_do_not_panic() {
        let mut x = 0x9e37_79b9_u32;
        for n in 0..4000usize {
            let bytes: AVec<u8> = (0..n % 23)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    let b = (x >> 9) as u8;
                    if x & 3 == 0 { b } else { b & 7 }
                })
                .collect();
            for desc in [false, true] {
                if let Ok(r) = Rows::read(bytes.as_slice(), desc) {
                    for i in 0..r.ids.len() {
                        let _ = r.list(i);
                    }
                    let _ = r.or(&r, desc);
                    let _ = r.phrase(&r, 1, desc);
                }
            }
            let _ = decode_poslist(bytes.as_slice());
        }
    }
}
