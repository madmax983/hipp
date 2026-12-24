//! Filling an index from a whole table: its entries are sorted, then
//! stored in key order as a bulk load, which packs the pages (the pin's
//! `sqlite3RefillIndex` over its sorter).
//!
//! The pin's sorter spills to temporary files. This one holds what fits
//! its budget, the smallest entries, and the caller reads the table again
//! for the next ones: any table can be indexed in bounded memory, and the
//! file comes out the same.

use super::*;
use crate::arena::sort_by;
use crate::record::{Fields, TextEnc};
use core::cmp::Ordering;

/// The entries of one pass over the table.
pub(crate) struct Sorter {
    root: u32,
    orders: AVec<KeyOrder>,
    enc: TextEnc,
    /// The most bytes to hold.
    cap: usize,
    bytes: AVec<u8>,
    /// Each entry's record in `bytes`: start and end.
    recs: AVec<(usize, usize)>,
    /// The last entry stored by the passes before.
    floor: Option<AVec<u8>>,
    /// The largest entry held when others had to be left for the next
    /// pass.
    top: Option<AVec<u8>>,
}

/// Compare two entries of an index.
fn cmp(a: &[u8], b: &[u8], orders: &[KeyOrder], enc: TextEnc) -> Ordering {
    for (j, (x, y)) in Fields::new(a).zip(Fields::new(b)).enumerate() {
        let o = orders.get(j).copied().unwrap_or_default();
        let c = compare_coll_in(&x, &y, o.coll, enc);
        if c != Ordering::Equal {
            return if o.desc { c.reverse() } else { c };
        }
    }
    Ordering::Equal
}

impl Sorter {
    /// A sorter for the index rooted at `root`, holding about `cap` bytes.
    pub fn new<S: Storage>(pager: &Pager<S>, root: u32, desc: &[KeyOrder], cap: usize) -> Sorter {
        let mut orders = AVec::new();
        orders.extend_from_slice(desc);
        #[cfg(feature = "without_rowid")]
        if let Some(o) = pager.wr.orders_of(root) {
            orders = o;
        }
        Sorter {
            root,
            orders,
            enc: pager.text_enc(),
            cap,
            bytes: AVec::new(),
            recs: AVec::new(),
            floor: None,
            top: None,
        }
    }

    fn rec(&self, i: usize) -> &[u8] {
        let (a, b) = self.recs.as_slice().get(i).copied().unwrap_or((0, 0));
        self.bytes.as_slice().get(a..b).unwrap_or_default()
    }

    /// Take the entry `payload` (as `index_insert` does), unless it is an
    /// earlier pass's or a later one's.
    pub fn add<S: Storage>(&mut self, pager: &Pager<S>, payload: &[u8]) -> Result<(), S::Error> {
        #[cfg(feature = "without_rowid")]
        let raw = match pager.wr.view_of(self.root) {
            crate::wr::WrView::Sec(i) => Some(pager.wr.sec_payload::<S::Error>(i, payload)?.0),
            _ => None,
        };
        #[cfg(feature = "without_rowid")]
        let payload = raw.as_ref().map_or(payload, |r| r.as_slice());
        let _ = pager;
        if self.above(&self.floor, payload) == Some(false)
            || self.above(&self.top, payload) == Some(true)
        {
            return Ok(());
        }
        let held = self.bytes.len() + 16 * self.recs.len();
        if held + payload.len() > self.cap
            || self.bytes.try_reserve(payload.len()).is_err()
            || self.recs.try_reserve(1).is_err()
        {
            self.halve();
            if self.above(&self.top, payload) == Some(true) {
                return Ok(());
            }
        }
        // (Not enough even so: an error, not an abort.)
        self.bytes.try_reserve(payload.len()).map_err(Error::from)?;
        self.recs.try_reserve(1).map_err(Error::from)?;
        let at = self.bytes.len();
        self.bytes.extend_from_slice(payload);
        self.recs.push((at, self.bytes.len()));
        Ok(())
    }

    /// Whether `payload` sorts after `bound`, when there is one.
    fn above(&self, bound: &Option<AVec<u8>>, payload: &[u8]) -> Option<bool> {
        let b = bound.as_ref()?.as_slice();
        Some(cmp(payload, b, self.orders.as_slice(), self.enc) == Ordering::Greater)
    }

    fn sort(&mut self) {
        let (bytes, orders, enc) = (self.bytes.as_slice(), self.orders.as_slice(), self.enc);
        let rec = |r: &(usize, usize)| bytes.get(r.0..r.1).unwrap_or_default();
        sort_by(self.recs.as_mut_slice(), &mut |a, b| {
            cmp(rec(a), rec(b), orders, enc)
        });
    }

    /// Leave the larger half of the entries for the next pass.
    fn halve(&mut self) {
        if self.recs.len() < 2 {
            return;
        }
        self.sort();
        self.recs.truncate(self.recs.len() / 2);
        self.top = Some(copy_bytes(self.rec(self.recs.len() - 1)));
        // Close the gaps, in the order the records lie.
        sort_by(self.recs.as_mut_slice(), &mut |a, b| a.0.cmp(&b.0));
        let mut to = 0;
        for r in self.recs.as_mut_slice() {
            let len = r.1 - r.0;
            self.bytes.as_mut_slice().copy_within(r.0..r.1, to);
            *r = (to, to + len);
            to += len;
        }
        self.bytes.truncate(to);
    }

    /// Store the entries held. `None` when two agree on their first
    /// `unique` fields, none of them NULL; `Some(false)` when the table
    /// must be read again for the rest.
    pub async fn store<S: Storage>(
        &mut self,
        pager: &mut Pager<S>,
        unique: Option<usize>,
    ) -> Result<Option<bool>, S::Error> {
        self.sort();
        for i in 0..self.recs.len() {
            let rec = self.rec(i);
            if let Some(n) = unique {
                let last = match i.checked_sub(1) {
                    Some(j) => Some(self.rec(j)),
                    None => self.floor.as_ref().map(|f| f.as_slice()),
                };
                let key = || Fields::new(rec).take(n);
                if last.is_some_and(|l| {
                    key().zip(Fields::new(l)).enumerate().all(|(j, (x, y))| {
                        let o = self.orders.as_slice().get(j).copied().unwrap_or_default();
                        compare_coll_in(&x, &y, o.coll, self.enc) == Ordering::Equal
                    })
                }) && key().all(|v| !matches!(v, Value::Null))
                {
                    return Ok(None);
                }
            }
            index_put(pager, self.root, rec, self.orders.as_slice(), None, true).await?;
        }
        if self.top.is_none() {
            return Ok(Some(true));
        }
        self.floor = self.top.take();
        self.recs.clear();
        self.bytes.clear();
        Ok(Some(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{Coll, encode_record};
    use crate::storage::{MemStorage, block_on};
    use alloc::vec::Vec;

    /// Load `keys` (each with its position as the rowid) with a budget of
    /// `cap` bytes; how many passes it took and the index's entries, or
    /// `None` for a UNIQUE violation.
    fn load(
        keys: &[Value<'_>],
        order: KeyOrder,
        cap: usize,
        unique: Option<usize>,
    ) -> Option<(usize, Vec<Vec<u8>>)> {
        block_on(async {
            let arena = crate::arena::Arena::new(crate::error::Scope::Transaction, 1024, 1 << 20);
            let (mut p, _) = Pager::open(MemStorage::new(), 64, 512, 7, arena)
                .await
                .unwrap();
            let (root, _) = p.alloc_page(1).await.unwrap();
            create_empty_index_root(&mut p, root).await.unwrap();
            let mut s = Sorter::new(&p, root, &[order], cap);
            let mut passes = 0;
            loop {
                passes += 1;
                for (i, k) in keys.iter().enumerate() {
                    let mut rec = AVec::new();
                    encode_record(&[*k, Value::Integer(i as i64)], &mut rec);
                    s.add(&p, rec.as_slice()).unwrap();
                }
                if s.store(&mut p, unique).await.unwrap()? {
                    break;
                }
            }
            let mut cur = IndexCursor::new(root, &[order]);
            let mut out = Vec::new();
            while let Some(e) = cur.next_entry(&mut p).await.unwrap() {
                let vals: Vec<Value<'_>> = e.values.iter().map(|v| v.as_value()).collect();
                let mut rec = AVec::new();
                encode_record(&vals, &mut rec);
                out.push(rec.as_slice().to_vec());
            }
            Some((passes, out))
        })
    }

    const WORDS: [&str; 6] = ["pear", "Apple", "fig", "apple", "Fig", "quince"];

    fn keys(n: usize) -> Vec<Value<'static>> {
        (0..n)
            .map(|i| match i % 4 {
                0 => Value::Null,
                1 => Value::Integer((i * 37 % 101) as i64),
                _ => Value::Text(WORDS[i * 7 % 6].as_bytes()),
            })
            .collect()
    }

    /// However little fits at once, the index is the same, in order.
    #[test]
    fn a_small_budget_only_adds_passes() {
        let keys = keys(if cfg!(miri) { 12 } else { 400 });
        for desc in [false, true] {
            for coll in [Coll::Binary, Coll::NoCase] {
                let order = KeyOrder { desc, coll };
                let (one, want) = load(&keys, order, 1 << 20, None).unwrap();
                assert_eq!((one, want.len()), (1, keys.len()));
                assert!(want.windows(2).all(|w| {
                    cmp(&w[0], &w[1], &[order], TextEnc::default()) == Ordering::Less
                }));
                for cap in [5 * keys.len(), 1] {
                    let (many, got) = load(&keys, order, cap, None).unwrap();
                    assert!(many > 1, "cap {cap}");
                    assert_eq!(got, want, "cap {cap}");
                }
            }
        }
    }

    /// Equal keys are found within a pass and across two; NULLs are never
    /// equal.
    #[test]
    fn unique_keys() {
        let text = |s: &'static str| Value::Text(s.as_bytes());
        let nocase = KeyOrder {
            desc: false,
            coll: Coll::NoCase,
        };
        let twice = [text("b"), text("a"), text("c"), text("B")];
        for cap in [1, 1 << 20] {
            assert!(load(&twice, KeyOrder::default(), cap, Some(1)).is_some());
            assert!(load(&twice, nocase, cap, Some(1)).is_none());
            assert!(load(&[Value::Null, Value::Null], nocase, cap, Some(1)).is_some());
        }
    }
}
