//! `snippet()`, `offsets()`, `matchinfo()` and `optimize()`
//! (`fts3_snippet.c`) over one matched row.

use super::config::Config;
use super::doclist::{Corrupt, get_varint};
use super::eval::{Cursor, Query};
use super::expr::Kind;
use crate::arena::AVec;
use crate::fts5::aux::text_of;
use crate::record::OwnedValue;
use alloc::rc::Rc;
use core::cell::{Cell, RefCell};

/// Per phrase and column: the hits in the whole table, and the rows
/// that have one.
pub type Stats = AVec<AVec<(u32, u32)>>;

/// What every row of one fts3 / fts4 cursor shares.
#[derive(Debug)]
pub struct AuxTab {
    pub cfg: Rc<Config>,
    /// The query (`None`: no MATCH, or one with no terms).
    pub query: Option<Query>,
    /// The table's `%_stat` totals.
    pub doctotal: Option<AVec<u8>>,
    /// `matchinfo`'s `x` totals, from the first row it is asked for.
    pub stats: RefCell<Option<Stats>>,
    /// The last `matchinfo` request (`Fts3Cursor::pMIBuffer`).
    pub format: RefCell<Option<AVec<u8>>>,
    /// `optimize()` merged the index, and no row has said so yet.
    pub optimized: Cell<bool>,
}

/// One row.
#[derive(Debug, Clone)]
pub struct AuxRow {
    pub tab: Rc<AuxTab>,
    pub cur: Option<Cursor>,
    /// The column values.
    pub texts: AVec<OwnedValue>,
    /// The row's `%_docsize` blob.
    pub docsize: Option<AVec<u8>>,
    /// The content table has no such row.
    pub missing: bool,
}

/// Which auxiliary function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuxFn {
    Snippet,
    Offsets,
    Matchinfo,
    Optimize,
}

impl AuxFn {
    #[must_use]
    pub const fn name(self) -> &'static [u8] {
        match self {
            Self::Snippet => b"snippet",
            Self::Offsets => b"offsets",
            Self::Matchinfo => b"matchinfo",
            Self::Optimize => b"optimize",
        }
    }

    #[must_use]
    pub fn lookup(name: &[u8]) -> Option<Self> {
        [
            (&b"snippet"[..], Self::Snippet),
            (b"offsets", Self::Offsets),
            (b"matchinfo", Self::Matchinfo),
            (b"optimize", Self::Optimize),
        ]
        .iter()
        .find(|(n, _)| name.eq_ignore_ascii_case(n))
        .map(|x| x.1)
    }
}

/// Why an auxiliary call fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuxErr {
    /// "wrong number of arguments to function snippet()".
    Args,
    /// "unrecognized matchinfo request: %c".
    Request(u8),
    /// A NULL marker (the pin's "out of memory").
    NullMark,
    /// The text of a contentless table's row ("SQL logic error").
    Logic,
    /// `SQLITE_CORRUPT_VTAB`.
    Corrupt,
}

impl From<Corrupt> for AuxErr {
    fn from(_: Corrupt) -> Self {
        Self::Corrupt
    }
}

/// `SnippetFragment`.
#[derive(Clone, Copy, Default)]
struct Fragment {
    col: usize,
    pos: i64,
    covered: u64,
    mask: u64,
}

fn u32s(out: &mut AVec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn cstr(z: &[u8]) -> &[u8] {
    z.split(|c| *c == 0).next().unwrap_or(&[])
}

impl AuxRow {
    /// Call `f` with the arguments after the table.
    ///
    /// # Errors
    /// See [`AuxErr`].
    pub fn call(&self, f: AuxFn, args: &[OwnedValue]) -> Result<OwnedValue, AuxErr> {
        match f {
            AuxFn::Snippet => self.snippet(args),
            AuxFn::Offsets => self.offsets(),
            AuxFn::Matchinfo => {
                let z = args.first().and_then(text_of);
                self.matchinfo(z.as_ref().map_or(b"pcx", |z| cstr(z.as_slice())))
            }
            AuxFn::Optimize => {
                let t: &[u8] = if self.tab.optimized.take() {
                    b"Index optimized"
                } else {
                    b"Index already optimal"
                };
                let mut v = AVec::new();
                v.extend_from_slice(t);
                Ok(OwnedValue::Text(v))
            }
        }
    }

    fn query(&self) -> Option<(&Query, &Cursor)> {
        Some((self.tab.query.as_ref()?, self.cur.as_ref()?))
    }

    fn ncol(&self) -> usize {
        self.tab.cfg.cols.len()
    }

    fn text(&self, c: usize) -> Option<AVec<u8>> {
        self.texts.as_slice().get(c).and_then(text_of)
    }

    /// The row's content must be there unless it is external.
    fn seek(&self) -> Result<(), AuxErr> {
        match &self.tab.cfg.content {
            None if self.missing => Err(AuxErr::Corrupt),
            Some(c) if c.is_empty() => Err(AuxErr::Logic),
            _ => Ok(()),
        }
    }

    // -----------------------------------------------------------
    // snippet()
    // -----------------------------------------------------------

    fn snippet(&self, args: &[OwnedValue]) -> Result<OwnedValue, AuxErr> {
        if args.len() > 5 {
            return Err(AuxErr::Args);
        }
        let text = |i: usize, d: &[u8]| match args.get(i) {
            None => {
                let mut v = AVec::new();
                v.extend_from_slice(d);
                Some(v)
            }
            Some(v) => text_of(v),
        };
        let int = |i: usize, d: i64| args.get(i).map_or(d, crate::func::int64_value);
        let (col, ntoken) = (int(3, -1), int(4, 15));
        let empty = Ok(OwnedValue::Text(AVec::new()));
        let marks = (text(0, b"<b>"), text(1, b"</b>"), text(2, b"<b>...</b>"));
        let (Some(open), Some(close), Some(dots)) = marks else {
            return Err(AuxErr::NullMark);
        };
        if ntoken == 0 || col >= self.ncol() as i64 {
            return empty;
        }
        self.seek()?;
        let Some((q, c)) = self.query() else {
            return empty;
        };
        let ntoken = ntoken.clamp(-64, 64);
        let cols = if col < 0 {
            0..self.ncol()
        } else {
            col as usize..col as usize + 1
        };
        let phrases = q.expr.phrases(q.expr.root);
        // Each phrase's token count and, per column, its offsets.
        let mut hits: AVec<AVec<(usize, AVec<i64>)>> = AVec::new();
        for k in cols.clone() {
            let mut v = AVec::new();
            for p in phrases.iter() {
                let n = match &q.expr.nodes[*p].kind {
                    Kind::Phrase(t, _) => t.len(),
                    _ => 0,
                };
                v.push((n, q.poslist(c, *p, k)?));
            }
            hits.push(v);
        }
        let mut frags = [Fragment::default(); 4];
        let mut n = 1;
        let size = loop {
            let size = if ntoken < 0 {
                -ntoken
            } else {
                (ntoken + n as i64 - 1) / n as i64
            };
            let (mut covered, mut seen) = (0u64, 0u64);
            for f in frags.iter_mut().take(n) {
                *f = Fragment::default();
                let mut best = -1;
                for (k, h) in cols.clone().zip(hits.iter()) {
                    let (x, score) = best_fragment(size, k, h.as_slice(), covered, &mut seen);
                    if score > best {
                        *f = x;
                        best = score;
                    }
                }
                covered |= f.covered;
            }
            if seen == covered || n == frags.len() {
                break size;
            }
            n += 1;
        };
        let mut out: Option<AVec<u8>> = None;
        for (i, f) in frags.iter().take(n).enumerate() {
            self.fragment(
                f,
                i > 0,
                i + 1 == n,
                size,
                [&open, &close, &dots].map(|m| cstr(m.as_slice())),
                &mut out,
            );
        }
        Ok(out.map_or(OwnedValue::Null, |v| {
            let n = cstr(v.as_slice()).len();
            let mut v = v;
            v.truncate(n);
            OwnedValue::Text(v)
        }))
    }

    /// `fts3SnippetText`: append fragment `f`, `size` tokens.
    fn fragment(
        &self,
        f: &Fragment,
        later: bool,
        last: bool,
        size: i64,
        [open, close, dots]: [&[u8]; 3],
        out: &mut Option<AVec<u8>>,
    ) {
        let Some(doc) = self.text(f.col) else {
            return;
        };
        let doc = doc.as_slice();
        let (mut pos, mut mask) = (f.pos, f.mask);
        let mut shifted = false;
        let (mut cur, mut end) = (-1i64, 0);
        let mut add = |z: &[u8]| {
            out.get_or_insert_with(AVec::new).extend_from_slice(z);
        };
        let mut done = false;
        self.tab.cfg.tok.tokenize(doc, &mut |_, s, e| {
            cur += 1;
            if cur < pos {
                return true;
            }
            if !shifted {
                self.shift(size, &doc[s..], &mut pos, &mut mask);
                shifted = true;
                if pos > 0 || later {
                    add(dots);
                } else if s > 0 {
                    add(&doc[..s]);
                }
                if cur < pos {
                    return true;
                }
            }
            if cur >= pos + size {
                if last {
                    add(dots);
                }
                done = true;
                return false;
            }
            let hit = mask >> (cur - pos) & 1 != 0;
            if cur > pos {
                add(&doc[end..s]);
            }
            if hit {
                add(open);
            }
            add(&doc[s..e]);
            if hit {
                add(close);
            }
            end = e;
            true
        });
        if !done {
            add(&doc[end..]);
        }
    }

    /// `fts3SnippetShift`: move the fragment so its hits are centred.
    fn shift(&self, size: i64, doc: &[u8], pos: &mut i64, mask: &mut u64) {
        if *mask == 0 {
            return;
        }
        let left = i64::from(mask.trailing_zeros());
        let right = size - 64 + i64::from(mask.leading_zeros());
        let want = (left - right) / 2;
        if want <= 0 {
            return;
        }
        let (mut cur, mut n) = (0, 0);
        let mut more = false;
        self.tab.cfg.tok.tokenize(doc, &mut |_, _, _| {
            cur = n;
            n += 1;
            more = cur < size + want;
            more
        });
        // (The text ran out: `more` still wanted a token.)
        let shift = i64::from(more || n == 0) + cur - size;
        if shift > 0 {
            *pos += shift;
            *mask >>= shift;
        }
    }

    // -----------------------------------------------------------
    // offsets()
    // -----------------------------------------------------------

    /// `sqlite3Fts3Offsets`.
    fn offsets(&self) -> Result<OwnedValue, AuxErr> {
        self.seek()?;
        let Some((q, c)) = self.query() else {
            return Ok(OwnedValue::Text(AVec::new()));
        };
        q.cancel(c);
        let mut out: AVec<u8> = AVec::new();
        for col in 0..self.ncol() {
            // (first token's offset, term number) of every hit.
            let mut hits: AVec<(i64, usize)> = AVec::new();
            let mut term = 0;
            for p in q.expr.phrases(q.expr.root).iter() {
                let n = match &q.expr.nodes[*p].kind {
                    Kind::Phrase(t, _) => t.len(),
                    _ => 0,
                };
                for x in q.poslist(c, *p, col)?.iter() {
                    for t in 0..n {
                        hits.push((x - (n - t - 1) as i64, term + t));
                    }
                }
                term += n;
            }
            let Some(doc) = self.text(col) else {
                continue;
            };
            crate::arena::sort_by(hits.as_mut_slice(), &mut Ord::cmp);
            let mut k = 0;
            let mut cur = -1;
            self.tab.cfg.tok.tokenize(doc.as_slice(), &mut |_, s, e| {
                cur += 1;
                while let Some((_, t)) = hits.as_slice().get(k).filter(|h| h.0 <= cur) {
                    for v in [col, *t, s, e - s] {
                        if !out.is_empty() {
                            out.push(b' ');
                        }
                        crate::record::render_int(v as i64, &mut out);
                    }
                    k += 1;
                }
                k < hits.len()
            });
            if k < hits.len() && cur >= 0 && self.tab.cfg.content.is_none() {
                return Err(AuxErr::Corrupt);
            }
        }
        Ok(if out.is_empty() {
            OwnedValue::Null
        } else {
            OwnedValue::Text(out)
        })
    }

    // -----------------------------------------------------------
    // matchinfo()
    // -----------------------------------------------------------

    /// `fts3GetMatchinfo`.
    fn matchinfo(&self, fmt: &[u8]) -> Result<OwnedValue, AuxErr> {
        let mut out = AVec::new();
        let Some((q, c)) = self.query() else {
            return Ok(OwnedValue::Blob(out));
        };
        let cfg = &self.tab.cfg;
        for f in fmt {
            let ok = match f {
                b'p' | b'c' | b's' | b'x' | b'y' | b'b' => true,
                b'n' | b'a' => cfg.fts4,
                b'l' => cfg.docsize,
                _ => false,
            };
            if !ok {
                return Err(AuxErr::Request(*f));
            }
        }
        let changed = {
            let mut last = self
                .tab
                .format
                .try_borrow_mut()
                .map_err(|_| AuxErr::Corrupt)?;
            let changed = last.as_ref().is_none_or(|z| z.as_slice() != fmt);
            if changed {
                let mut z = AVec::new();
                z.extend_from_slice(fmt);
                *last = Some(z);
            }
            changed
        };
        let phrases = q.expr.phrases(q.expr.root);
        let ncol = self.ncol();
        for f in fmt {
            match f {
                b'p' => u32s(&mut out, phrases.len() as u32),
                b'c' => u32s(&mut out, ncol as u32),
                b'n' => u32s(&mut out, self.doctotal()?.0 as u32),
                b'a' => {
                    let (n, z, mut i) = self.doctotal()?;
                    for _ in 0..ncol {
                        let t = get_varint(z, &mut i);
                        if i > z.len() {
                            return Err(AuxErr::Corrupt);
                        }
                        u32s(&mut out, ((i64::from(t as u32) + n / 2) / n) as u32);
                    }
                }
                b'l' => {
                    let z = self.docsize.as_ref().ok_or(AuxErr::Corrupt)?.as_slice();
                    let mut i = 0;
                    for _ in 0..ncol {
                        let t = get_varint(z, &mut i);
                        if i > z.len() {
                            return Err(AuxErr::Corrupt);
                        }
                        u32s(&mut out, t as u32);
                    }
                }
                b's' => self.lcs(q, c, phrases.as_slice(), &mut out)?,
                b'x' => {
                    if changed {
                        q.retest();
                    }
                    if self.tab.stats.try_borrow().is_ok_and(|s| s.is_none()) {
                        let n = if q.leaves.iter().any(|l| l.full.is_some()) {
                            self.doctotal()?.0
                        } else {
                            0
                        };
                        let s = q.stats(c, ncol, n)?;
                        *self
                            .tab
                            .stats
                            .try_borrow_mut()
                            .map_err(|_| AuxErr::Corrupt)? = Some(s);
                    }
                    let st = self.tab.stats.try_borrow().map_err(|_| AuxErr::Corrupt)?;
                    let st = st.as_ref().ok_or(AuxErr::Corrupt)?;
                    for (p, s) in phrases.iter().zip(st.iter()) {
                        for (col, (hits, docs)) in s.iter().enumerate() {
                            u32s(&mut out, q.poslist(c, *p, col)?.len() as u32);
                            u32s(&mut out, *hits);
                            u32s(&mut out, *docs);
                        }
                    }
                }
                // y: hits per column; b: a bitmap of the columns hit.
                _ => {
                    for p in phrases.iter() {
                        let mut n: AVec<u32> = AVec::filled(0, ncol);
                        if q.on_row(c, *p) {
                            for x in q.positions(c, *p)?.iter() {
                                *n.as_mut_slice()
                                    .get_mut((x >> 32) as usize)
                                    .ok_or(AuxErr::Corrupt)? += 1;
                            }
                        }
                        if *f == b'y' {
                            for v in n.iter() {
                                u32s(&mut out, *v);
                            }
                        } else {
                            for w in n.as_slice().chunks(32) {
                                let bits = w.iter().enumerate();
                                u32s(
                                    &mut out,
                                    bits.fold(0, |m, (i, v)| m | u32::from(*v > 0) << i),
                                );
                            }
                        }
                    }
                }
            }
        }
        Ok(OwnedValue::Blob(out))
    }

    /// `fts3MatchinfoSelectDoctotal`: the row count, and the totals
    /// with where the first column's starts.
    fn doctotal(&self) -> Result<(i64, &[u8], usize), AuxErr> {
        let z = self
            .tab
            .doctotal
            .as_ref()
            .ok_or(AuxErr::Corrupt)?
            .as_slice();
        let mut i = 0;
        let n = get_varint(z, &mut i);
        if n <= 0 || i > z.len() {
            return Err(AuxErr::Corrupt);
        }
        Ok((n, z, i))
    }

    /// `fts3MatchinfoLcs`: per column, the longest run of phrases that
    /// follow one another in the text as in the query.
    fn lcs(
        &self,
        q: &Query,
        c: &Cursor,
        phrases: &[usize],
        out: &mut AVec<u8>,
    ) -> Result<(), AuxErr> {
        for col in 0..self.ncol() {
            // Each phrase's offsets less the tokens before its end.
            let mut its: AVec<(AVec<i64>, usize)> = AVec::new();
            let mut ntok = 0;
            for p in phrases {
                if let Kind::Phrase(t, _) = &q.expr.nodes[*p].kind {
                    ntok += t.len() as i64;
                }
                let v = q.poslist(c, *p, col)?;
                its.push((v.iter().map(|x| x - ntok).collect(), 0));
            }
            let mut best = 0u32;
            loop {
                let mut adv: Option<(i64, usize)> = None;
                let mut run = 0;
                let mut prev = None;
                for (i, (v, k)) in its.iter().enumerate() {
                    let at = v.as_slice().get(*k).copied();
                    if let Some(x) = at {
                        if adv.is_none_or(|a| x < a.0) {
                            adv = Some((x, i));
                        }
                        run = if run == 0 || prev == at { run + 1 } else { 1 };
                        best = best.max(run);
                    } else {
                        run = 0;
                    }
                    prev = at;
                }
                let Some((_, i)) = adv else {
                    break;
                };
                its[i].1 += 1;
            }
            u32s(out, best);
        }
        Ok(())
    }
}

/// `fts3BestSnippet`: the best `size`-token window of column `col`,
/// given each phrase's length and offsets there.
fn best_fragment(
    size: i64,
    col: usize,
    hits: &[(usize, AVec<i64>)],
    covered: u64,
    seen: &mut u64,
) -> (Fragment, i64) {
    let mut best = (
        Fragment {
            col,
            ..Fragment::default()
        },
        -1,
    );
    for (i, h) in hits.iter().enumerate() {
        if !h.1.is_empty() {
            *seen |= 1 << (i % 64);
        }
    }
    let mut at = 0;
    loop {
        // Score the window that starts at `at`.
        let mut score = 0;
        let mut f = Fragment {
            col,
            pos: at,
            ..Fragment::default()
        };
        for (i, (n, v)) in hits.iter().enumerate() {
            for x in v.iter().filter(|x| **x >= at && **x < at + size) {
                let bit = 1u64 << (i % 64);
                score += if (f.covered | covered) & bit != 0 {
                    1
                } else {
                    1000
                };
                f.covered |= bit;
                for j in 0..(*n as i64).min(size) {
                    f.mask |= (1u64 << (x - at)) >> j;
                }
            }
        }
        if score > best.1 {
            best = (f, score);
        }
        // The next window ends at the next hit past this one.
        let next = hits
            .iter()
            .filter_map(|h| h.1.iter().find(|x| **x >= at + size))
            .min();
        let Some(x) = next else {
            return best;
        };
        at = x - size + 1;
    }
}
