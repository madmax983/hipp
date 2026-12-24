//! An fts3 / fts4 table's definition: the module arguments of
//! `CREATE VIRTUAL TABLE` as `fts3InitVtab` reads them.

use super::tok::{TokErr, Tokenizer, dequote, is_id_char, next_token};
use crate::arena::AVec;

/// A connected fts3 / fts4 table's definition.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct Config {
    /// `fts4` (false: `fts3`).
    pub fts4: bool,
    /// The user columns. Empty while [`Self::auto_cols`].
    pub cols: AVec<AVec<u8>>,
    /// Per column, `notindexed=`.
    pub notindexed: AVec<bool>,
    pub tok: Tokenizer,
    /// `prefix=`: the lengths of prefix indexes 1, 2, ...
    pub prefix: AVec<i32>,
    /// `content=`: the external table (empty for a contentless one).
    pub content: Option<AVec<u8>>,
    pub langid: Option<AVec<u8>>,
    pub compress: Option<AVec<u8>>,
    pub uncompress: Option<AVec<u8>>,
    /// `order=desc`: doclists run by descending docid.
    pub desc: bool,
    /// The `%_docsize` table (fts4 without `matchinfo=fts3`).
    pub docsize: bool,
    /// The columns are the content table's (`content=` and no column
    /// given): [`Self::set_columns`] completes the definition.
    pub auto_cols: bool,
    /// `notindexed=` names still to be matched to columns.
    noindex: AVec<AVec<u8>>,
}

/// Why a definition was refused: the pin's message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CfgErr(pub AVec<u8>);

pub(super) fn cat(parts: &[&[u8]]) -> AVec<u8> {
    let mut v = AVec::new();
    for p in parts {
        v.extend_from_slice(p);
    }
    v
}

fn err<T>(parts: &[&[u8]]) -> Result<T, CfgErr> {
    Err(CfgErr(cat(parts)))
}

/// `sqlite3Fts3ReadInt`: the digits at `z[at..]` as a number and how
/// many there are (`None`: above `i32::MAX`).
#[must_use]
pub fn read_int(z: &[u8], at: usize) -> Option<(i32, usize)> {
    let mut v = 0i64;
    let mut n = 0;
    while let Some(c) = z.get(at + n).filter(|c| c.is_ascii_digit()) {
        v = v * 10 + i64::from(c - b'0');
        n += 1;
        if v > i64::from(i32::MAX) {
            return None;
        }
    }
    Some((v as i32, n))
}

/// `fts3PrefixParameter`.
fn prefixes(z: &[u8]) -> Option<AVec<i32>> {
    let mut out = AVec::new();
    if z.is_empty() {
        return Some(out);
    }
    let mut left = 1 + z.iter().filter(|c| **c == b',').count();
    let mut p = 0;
    while left > 0 {
        left -= 1;
        // (A number that overflows is re-read, and ignored, until
        // the list runs out.)
        let Some((v, n)) = read_int(z, p) else {
            continue;
        };
        if n == 0 {
            return None;
        }
        p += n + 1;
        if v > 0 && v <= 10_000_000 {
            out.push(v);
        }
    }
    Some(out)
}

impl Config {
    /// Read the module arguments `args`.
    ///
    /// # Errors
    /// The pin's message for an argument it refuses.
    pub fn parse(fts4: bool, args: &[&[u8]]) -> Result<Self, CfgErr> {
        let mut tok = None;
        let mut raw: AVec<AVec<u8>> = AVec::new();
        let (mut prefix, mut content, mut langid) = (None, None, None);
        let (mut compress, mut uncompress) = (None, None);
        let (mut desc, mut docsize) = (false, fts4);
        let mut noindex = AVec::new();
        for z in args {
            if tok.is_none()
                && z.len() > 8
                && z[..8].eq_ignore_ascii_case(b"tokenize")
                && !is_id_char(z[8])
            {
                tok = Some(Tokenizer::parse(&z[9..]).map_err(|e| {
                    CfgErr(match e {
                        TokErr::Unknown(n) => cat(&[b"unknown tokenizer: ", n.as_slice()]),
                        TokErr::Args => cat(&[b"unknown tokenizer"]),
                    })
                })?);
                continue;
            }
            let Some(eq) = z.iter().position(|c| *c == b'=').filter(|_| fts4) else {
                raw.push(cat(&[z]));
                continue;
            };
            let v = dequote(&z[eq + 1..]);
            let key = z[..eq].to_ascii_lowercase();
            match key.as_slice() {
                b"matchinfo" => {
                    if !v.as_slice().eq_ignore_ascii_case(b"fts3") {
                        return err(&[b"unrecognized matchinfo: ", v.as_slice()]);
                    }
                    docsize = false;
                }
                b"prefix" => prefix = Some(v),
                b"compress" => compress = Some(v),
                b"uncompress" => uncompress = Some(v),
                b"order" => {
                    desc = v.as_slice().eq_ignore_ascii_case(b"desc");
                    if !desc && !v.as_slice().eq_ignore_ascii_case(b"asc") {
                        return err(&[b"unrecognized order: ", v.as_slice()]);
                    }
                }
                b"content" => content = Some(v),
                b"languageid" => langid = Some(v),
                b"notindexed" => noindex.push(v),
                _ => return err(&[b"unrecognized parameter: ", z]),
            }
        }
        if content.is_some() {
            compress = None;
            uncompress = None;
        }
        let auto_cols = content.is_some() && raw.is_empty();
        let tok = match tok {
            Some(t) => t,
            None => Tokenizer::parse(b"simple").map_err(|_| CfgErr(AVec::new()))?,
        };
        let p = prefix.unwrap_or_default();
        let Some(prefix) = prefixes(p.as_slice()) else {
            return err(&[b"error parsing prefix parameter: ", p.as_slice()]);
        };
        let mut cfg = Self {
            fts4,
            cols: AVec::new(),
            notindexed: AVec::new(),
            tok,
            prefix,
            content,
            langid,
            compress,
            uncompress,
            desc,
            docsize,
            auto_cols,
            noindex,
        };
        if !auto_cols {
            cfg.set_columns(raw)?;
        }
        Ok(cfg)
    }

    /// The columns: each argument's (or content column's) first token.
    ///
    /// # Errors
    /// A `notindexed=` naming none of them, or `compress=` without
    /// `uncompress=` (or the other way round).
    pub fn set_columns(&mut self, mut raw: AVec<AVec<u8>>) -> Result<(), CfgErr> {
        if self.auto_cols {
            // The languageid= column of the content table is not a
            // text column.
            if let Some(l) = &self.langid
                && let Some(i) = raw
                    .iter()
                    .position(|c| c.as_slice().eq_ignore_ascii_case(l.as_slice()))
            {
                raw.remove_at(i);
            }
            self.auto_cols = false;
        }
        if raw.is_empty() {
            raw.push(cat(&[b"content"]));
        }
        let mut used: AVec<bool> = AVec::filled(false, self.noindex.len());
        for r in raw.iter() {
            let name = next_token(r.as_slice())
                .map_or_else(AVec::new, |(s, n)| dequote(&r.as_slice()[s..s + n]));
            let mut no = false;
            for (x, u) in self.noindex.iter().zip(used.as_mut_slice()) {
                if !*u && x.as_slice().eq_ignore_ascii_case(name.as_slice()) {
                    *u = true;
                    no = true;
                }
            }
            self.notindexed.push(no);
            self.cols.push(name);
        }
        let mut missing = self.noindex.iter().zip(used.iter()).filter(|(_, u)| !**u);
        if let Some((x, _)) = missing.next_back() {
            return err(&[b"no such column: ", x.as_slice()]);
        }
        if self.compress.is_some() != self.uncompress.is_some() {
            let miss: &[u8] = if self.compress.is_none() {
                b"compress"
            } else {
                b"uncompress"
            };
            return err(&[b"missing ", miss, b" parameter in fts4 constructor"]);
        }
        Ok(())
    }

    /// How many indexes there are: the terms and each prefix length.
    #[must_use]
    pub fn nindex(&self) -> usize {
        1 + self.prefix.len()
    }

    /// Whether the declared table would name a column twice: its own
    /// columns, then `table`, `docid` and the language id. (The pin's
    /// `sqlite3_declare_vtab` refuses the declaration.)
    #[must_use]
    pub fn names_clash(&self, table: &[u8]) -> bool {
        let hidden = [table, b"docid", self.langid_name()];
        let all = || {
            self.cols
                .iter()
                .map(AVec::as_slice)
                .chain(hidden.iter().copied())
        };
        all()
            .enumerate()
            .any(|(i, a)| all().skip(i + 1).any(|b| a.eq_ignore_ascii_case(b)))
    }

    /// The hidden language id column's name.
    #[must_use]
    pub fn langid_name(&self) -> &[u8] {
        self.langid.as_ref().map_or(b"__langid", |l| l.as_slice())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(args: &[&[u8]]) -> AVec<u8> {
        Config::parse(true, args).unwrap_err().0
    }

    #[test]
    fn options_and_columns() {
        let c = Config::parse(
            true,
            &[
                b"a int",
                b"'b b'",
                b"prefix=\"1,3\"",
                b"order=DESC",
                b"languageid=l",
            ],
        )
        .unwrap();
        assert_eq!(c.cols.len(), 2);
        assert_eq!(c.cols[1].as_slice(), b"b b");
        assert_eq!(c.prefix.as_slice(), &[1, 3]);
        assert_eq!(c.nindex(), 3);
        assert!(c.desc && c.docsize && c.fts4);
        assert_eq!(c.langid_name(), b"l");
        assert!(!c.names_clash(b"t"));
        assert!(c.names_clash(b"A"));
        // fts3 takes an option it does not know as a column.
        let c = Config::parse(false, &[b"a", b"foo=x"]).unwrap();
        assert_eq!(c.cols.len(), 2);
        assert_eq!(c.langid_name(), b"__langid");
    }

    #[test]
    fn refusals_say_why() {
        assert_eq!(
            refused(&[b"a", b"foo=x"]).as_slice(),
            b"unrecognized parameter: foo=x"
        );
        assert_eq!(
            refused(&[b"a", b"order=up"]).as_slice(),
            b"unrecognized order: up"
        );
        assert_eq!(
            refused(&[b"a", b"notindexed=z"]).as_slice(),
            b"no such column: z"
        );
        assert_eq!(read_int(b"12x", 0), Some((12, 2)));
    }
}
