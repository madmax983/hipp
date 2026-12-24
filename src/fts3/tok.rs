//! The FTS3 tokenizers: `simple`, `porter` and `unicode61`
//! (`fts3_tokenizer1.c`, `fts3_porter.c`, `fts3_unicode.c`) and the
//! argument scanner of `fts3_tokenizer.c`.
//!
//! The Unicode tables are fts5's: every code point was compared with
//! the pin's `fts3_unicode2.c` (alphanumeric class, diacritics and all
//! three folds) and only surrogates and U+FFFE/FFFF differ, which
//! the UTF-8 reader maps to U+FFFD first.

use crate::arena::AVec;
use crate::fts5::tok::{category, fold, is_diacritic, read_utf8, write_utf8};

/// The categories `sqlite3FtsUnicodeIsalnum` takes as token
/// characters: L*, N*, Co and the unclassified class.
const ALNUM: u32 = 1
    | (1 << 5)
    | (1 << 6)
    | (1 << 7)
    | (1 << 8)
    | (1 << 9)
    | (1 << 30)
    | (1 << 13)
    | (1 << 14)
    | (1 << 15)
    | (1 << 31);

/// A tokenizer a table names in `tokenize=`.
#[derive(Debug, Clone)]
pub enum Tokenizer {
    /// `simple`: ASCII delimiters, ASCII case folding.
    Simple(Box128),
    /// `porter`: identifier characters, stemmed.
    Porter,
    /// `unicode61`: `remove_diacritics` and the exceptions
    /// `tokenchars=` / `separators=` make, sorted.
    Unicode(u8, AVec<u32>),
}

/// The delimiter set of [`Tokenizer::Simple`]: one bit per ASCII code.
pub type Box128 = u128;

/// Why a tokenizer could not be made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokErr {
    /// "unknown tokenizer: %s".
    Unknown(AVec<u8>),
    /// The arguments were refused ("unknown tokenizer").
    Args,
}

/// `sqlite3Fts3IsIdChar`.
#[must_use]
pub const fn is_id_char(c: u8) -> bool {
    c >= 0x80 || c.is_ascii_alphanumeric() || c == b'_' || c == b'$'
}

/// `sqlite3Fts3NextToken`: the start and length of the first token of
/// `z` (an identifier or a quoted string), or `None`.
#[must_use]
pub fn next_token(z: &[u8]) -> Option<(usize, usize)> {
    let at = |i: usize| z.get(i).copied().unwrap_or(0);
    let mut i = 0;
    loop {
        let c = at(i);
        let mut e = i;
        match c {
            0 => return None,
            b'\'' | b'"' | b'`' => {
                loop {
                    e += 1;
                    if at(e) == 0 {
                        break;
                    }
                    if at(e) == c {
                        e += 1;
                        if at(e) != c {
                            break;
                        }
                    }
                }
                return Some((i, e - i));
            }
            b'[' => {
                e += 1;
                while at(e) != 0 && at(e) != b']' {
                    e += 1;
                }
                if at(e) != 0 {
                    e += 1;
                }
                return Some((i, e - i));
            }
            _ if is_id_char(c) => {
                while is_id_char(at(e)) {
                    e += 1;
                }
                return Some((i, e - i));
            }
            _ => i += 1,
        }
    }
}

/// `sqlite3Fts3Dequote`: `z` without its quotes (unchanged when it
/// starts with none).
#[must_use]
pub fn dequote(z: &[u8]) -> AVec<u8> {
    let mut out = AVec::new();
    let q = match z.first() {
        Some(b'[') => b']',
        Some(c @ (b'\'' | b'"' | b'`')) => *c,
        _ => {
            out.extend_from_slice(z);
            return out;
        }
    };
    let mut i = 1;
    while let Some(&c) = z.get(i) {
        if c == q {
            if z.get(i + 1) != Some(&q) {
                break;
            }
            i += 1;
        }
        out.push(c);
        i += 1;
    }
    out
}

impl Tokenizer {
    /// `sqlite3Fts3InitTokenizer`: the tokenizer `spec` names, with
    /// its arguments.
    ///
    /// # Errors
    /// An unknown name or an argument the tokenizer refuses.
    pub fn parse(spec: &[u8]) -> Result<Self, TokErr> {
        // (With no token at all the pin looks up the text as it is.)
        let mut words: AVec<AVec<u8>> = AVec::new();
        let mut z = spec;
        while let Some((s, n)) = next_token(z) {
            words.push(dequote(z.get(s..s + n).unwrap_or(&[])));
            z = z.get(s + n + 1..).unwrap_or(&[]);
        }
        match words.as_slice().split_first() {
            Some((name, args)) => Self::create(name.as_slice(), args),
            None => Err(TokErr::Unknown(dequote(spec))),
        }
    }

    /// `xCreate` of tokenizer module `name`.
    ///
    /// # Errors
    /// An unknown name or an argument the tokenizer refuses.
    pub fn create(name: &[u8], args: &[AVec<u8>]) -> Result<Self, TokErr> {
        match name {
            b"simple" => {
                let mut set = 0u128;
                // (The pin reads argument 1, not 0, of its list: the
                // first word after the name is ignored.)
                if let Some(a) = args.get(1) {
                    for c in a.iter() {
                        if *c >= 0x80 {
                            return Err(TokErr::Args);
                        }
                        set |= 1 << *c;
                    }
                } else {
                    for c in 1..0x80u8 {
                        if !c.is_ascii_alphanumeric() {
                            set |= 1 << c;
                        }
                    }
                }
                Ok(Self::Simple(set))
            }
            b"porter" => Ok(Self::Porter),
            b"unicode61" => {
                let mut rd = 1;
                let mut exc: AVec<u32> = AVec::new();
                for a in args {
                    let (chars, on) = match a.as_slice() {
                        b"remove_diacritics=0" => {
                            rd = 0;
                            continue;
                        }
                        b"remove_diacritics=1" => {
                            rd = 1;
                            continue;
                        }
                        b"remove_diacritics=2" => {
                            rd = 2;
                            continue;
                        }
                        x => {
                            if let Some(v) = x.strip_prefix(b"tokenchars=") {
                                (v, true)
                            } else if let Some(v) = x.strip_prefix(b"separators=") {
                                (v, false)
                            } else {
                                return Err(TokErr::Args);
                            }
                        }
                    };
                    let mut i = 0;
                    while i < chars.len() {
                        let c = read_utf8(chars, &mut i);
                        if alnum(c) != on && !is_diacritic(c) {
                            let p = exc.as_slice().partition_point(|x| *x < c);
                            exc.insert_at(p, c);
                        }
                    }
                }
                Ok(Self::Unicode(rd, exc))
            }
            _ => {
                let mut n = AVec::new();
                n.extend_from_slice(name);
                Err(TokErr::Unknown(n))
            }
        }
    }

    /// Call `cb(token, start, end)` for each token of `text`, in
    /// order, while it returns true.
    pub fn tokenize(&self, text: &[u8], cb: &mut dyn FnMut(&[u8], usize, usize) -> bool) {
        match self {
            Self::Simple(set) => runs(text, &|c| c < 0x80 && set >> c & 1 != 0, &mut |s, e| {
                let t = text.get(s..e).unwrap_or(&[]);
                let low: AVec<u8> = t.iter().map(u8::to_ascii_lowercase).collect();
                cb(low.as_slice(), s, e)
            }),
            Self::Porter => {
                // porterIdChar.
                let delim = |c: u8| c < 0x80 && !c.is_ascii_alphanumeric() && c != b'_';
                runs(text, &delim, &mut |s, e| {
                    let t = porter(text.get(s..e).unwrap_or(&[]));
                    cb(t.as_slice(), s, e)
                });
            }
            Self::Unicode(rd, exc) => unicode(*rd, exc.as_slice(), text, cb),
        }
    }

    /// The first token of `text`, when it has one.
    #[must_use]
    pub fn first(&self, text: &[u8]) -> Option<(AVec<u8>, usize, usize)> {
        let mut r = None;
        self.tokenize(text, &mut |t, s, e| {
            let mut v = AVec::new();
            v.extend_from_slice(t);
            r = Some((v, s, e));
            false
        });
        r
    }
}

fn alnum(c: u32) -> bool {
    ALNUM & (1 << category(c)) != 0
}

/// The maximal runs of `text` with no `delim` byte.
fn runs(text: &[u8], delim: &dyn Fn(u8) -> bool, cb: &mut dyn FnMut(usize, usize) -> bool) {
    let mut i = 0;
    while i < text.len() {
        let s = i + text[i..].iter().take_while(|c| delim(**c)).count();
        let e = s + text[s..].iter().take_while(|c| !delim(**c)).count();
        if e > s && !cb(s, e) {
            return;
        }
        i = e;
    }
}

/// `unicodeNext`, repeated.
fn unicode(rd: u8, exc: &[u32], text: &[u8], cb: &mut dyn FnMut(&[u8], usize, usize) -> bool) {
    let is = |c: u32| alnum(c) ^ exc.binary_search(&c).is_ok();
    let mut out = AVec::new();
    let mut i = 0;
    loop {
        let mut start = i;
        let mut c = 0;
        while i < text.len() {
            c = read_utf8(text, &mut i);
            if is(c) {
                break;
            }
            start = i;
        }
        if start >= text.len() {
            return;
        }
        out.clear();
        let mut end;
        loop {
            end = i;
            let f = fold(c, rd);
            if f != 0 {
                write_utf8(&mut out, f);
            }
            if i >= text.len() {
                break;
            }
            c = read_utf8(text, &mut i);
            if !is(c) && !is_diacritic(c) {
                break;
            }
        }
        if !cb(out.as_slice(), start, end) {
            return;
        }
    }
}

// ---------------------------------------------------------------
// The Porter stemmer (fts3_porter.c). It works on the word reversed
// in a buffer that ends in NULs, as the pin's does.
// ---------------------------------------------------------------

/// `isVowel` / `isConsonant` in one: `Some(true)` for a vowel, `None`
/// at the end of the word.
fn vowel(z: &[u8]) -> Option<bool> {
    match z.first() {
        None | Some(0) => None,
        Some(b'a' | b'e' | b'i' | b'o' | b'u') => Some(true),
        // y is a vowel after a consonant.
        Some(b'y') => Some(vowel(z.get(1..).unwrap_or(&[])) == Some(false)),
        Some(_) => Some(false),
    }
}

/// `z` past its leading vowels (`v`) or consonants.
fn past(mut z: &[u8], v: bool) -> &[u8] {
    while vowel(z) == Some(v) {
        z = z.get(1..).unwrap_or(&[]);
    }
    z
}

fn at_end(z: &[u8]) -> bool {
    z.first().is_none_or(|c| *c == 0)
}

/// The measure of the stem `z`, capped at 2.
fn measure(z: &[u8]) -> u8 {
    let mut n = 0;
    let mut z = z;
    while n < 2 {
        z = past(z, true);
        if at_end(z) {
            break;
        }
        z = past(z, false);
        if at_end(z) {
            break;
        }
        n += 1;
    }
    n
}

fn has_vowel(z: &[u8]) -> bool {
    !at_end(past(z, false))
}

/// `star_oh`: consonant-vowel-consonant, the last not w, x or y.
fn star_oh(z: &[u8]) -> bool {
    let is = |i: usize, v: bool| vowel(z.get(i..).unwrap_or(&[])) == Some(v);
    is(0, false) && !matches!(z.first(), Some(b'w' | b'x' | b'y')) && is(1, true) && is(2, false)
}

/// The condition of a rule.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cond {
    Always,
    /// The measure is at least this.
    M(u8),
    Vowel,
}

/// A rule: the reversed suffix, its replacement and the condition.
type Rule = (&'static [u8], &'static [u8], Cond);

/// `stem`: whether the suffix of `rule` is there (it is replaced when
/// the condition holds too).
fn stem(b: &mut [u8; 28], z: &mut usize, rule: &Rule) -> bool {
    let (from, to, cond) = *rule;
    if !b.get(*z..).is_some_and(|w| w.starts_with(from)) {
        return false;
    }
    let mut p = *z + from.len();
    let rest = b.get(p..).unwrap_or(&[]);
    let ok = match cond {
        Cond::Always => true,
        Cond::M(n) => measure(rest) >= n,
        Cond::Vowel => has_vowel(rest),
    };
    if ok {
        for c in to {
            p -= 1;
            b[p] = *c;
        }
        *z = p;
    }
    true
}

/// The first rule whose suffix is there decides.
fn step(b: &mut [u8; 28], z: &mut usize, rules: &[Rule]) -> bool {
    rules.iter().any(|r| stem(b, z, r))
}

const M0: Cond = Cond::M(1);
const M1: Cond = Cond::M(2);

/// Step 1a.
const S1A: &[Rule] = &[
    (b"sess", b"ss", Cond::Always),
    (b"sei", b"i", Cond::Always),
    (b"ss", b"ss", Cond::Always),
];
/// The endings step 1b adds an `e` to.
const S1B: &[Rule] = &[
    (b"ta", b"ate", Cond::Always),
    (b"lb", b"ble", Cond::Always),
    (b"zi", b"ize", Cond::Always),
];
/// Step 2, by the word's last letter but one.
const S2: &[Rule] = &[
    (b"lanoita", b"ate", M0),
    (b"lanoit", b"tion", M0),
    (b"icne", b"ence", M0),
    (b"icna", b"ance", M0),
    (b"rezi", b"ize", M0),
    (b"igol", b"log", M0),
    (b"ilb", b"ble", M0),
    (b"illa", b"al", M0),
    (b"iltne", b"ent", M0),
    (b"ile", b"e", M0),
    (b"ilsuo", b"ous", M0),
    (b"noitazi", b"ize", M0),
    (b"noita", b"ate", M0),
    (b"rota", b"ate", M0),
    (b"msila", b"al", M0),
    (b"ssenevi", b"ive", M0),
    (b"ssenluf", b"ful", M0),
    (b"ssensuo", b"ous", M0),
    (b"itila", b"al", M0),
    (b"itivi", b"ive", M0),
    (b"itilib", b"ble", M0),
];
/// Step 3.
const S3: &[Rule] = &[
    (b"etaci", b"ic", M0),
    (b"evita", b"", M0),
    (b"ezila", b"al", M0),
    (b"itici", b"ic", M0),
    (b"laci", b"ic", M0),
    (b"luf", b"", M0),
    (b"ssen", b"", M0),
];

/// `porter_stemmer`.
fn porter(w: &[u8]) -> AVec<u8> {
    let n = w.len();
    if !(3..21).contains(&n) || !w.iter().all(u8::is_ascii_alphabetic) {
        return copy_stemmer(w);
    }
    let mut b = [0u8; 28];
    let mut z = 23 - n;
    for (i, c) in w.iter().enumerate() {
        b[22 - i] = c.to_ascii_lowercase();
    }
    if b[z] == b's' && !step(&mut b, &mut z, S1A) {
        z += 1;
    }
    let z2 = z;
    if !stem(&mut b, &mut z, &(b"dee", b"ee", M0))
        && (stem(&mut b, &mut z, &(b"gni", b"", Cond::Vowel))
            || stem(&mut b, &mut z, &(b"de", b"", Cond::Vowel)))
        && z != z2
        && !step(&mut b, &mut z, S1B)
    {
        let r = &b[z..];
        if vowel(r) == Some(false) && r[0] == r[1] && !matches!(r[0], b'l' | b's' | b'z') {
            z += 1;
        } else if measure(r) == 1 && star_oh(r) {
            z -= 1;
            b[z] = b'e';
        }
    }
    if b[z] == b'y' && has_vowel(&b[z + 1..]) {
        b[z] = b'i';
    }
    step(&mut b, &mut z, S2);
    step(&mut b, &mut z, S3);
    // Step 4: the suffix goes when the measure before it is above 1.
    let cut = |z: &mut usize, b: &[u8; 28], k: usize| {
        if measure(&b[*z + k..]) > 1 {
            *z += k;
        }
    };
    let (a0, a2, a3) = (b[z], b[z + 2], b[z + 3]);
    match b[z + 1] {
        b'a' if a0 == b'l' => cut(&mut z, &b, 2),
        b'c' if a0 == b'e' && a2 == b'n' && matches!(a3, b'a' | b'e') => cut(&mut z, &b, 4),
        b'e' if a0 == b'r' => cut(&mut z, &b, 2),
        b'i' if a0 == b'c' => cut(&mut z, &b, 2),
        b'l' if a0 == b'e' && a2 == b'b' && matches!(a3, b'a' | b'i') => cut(&mut z, &b, 4),
        b'n' if a0 == b't' && a2 == b'a' => cut(&mut z, &b, 3),
        b'n' if a0 == b't' && a2 == b'e' => {
            step(
                &mut b,
                &mut z,
                &[(b"tneme", b"", M1), (b"tnem", b"", M1), (b"tne", b"", M1)],
            );
        }
        b'o' if a0 == b'u' => cut(&mut z, &b, 2),
        b'o' if matches!(a3, b's' | b't') => {
            stem(&mut b, &mut z, &(b"noi", b"", M1));
        }
        b's' if a0 == b'm' && a2 == b'i' => cut(&mut z, &b, 3),
        b't' => {
            step(&mut b, &mut z, &[(b"eta", b"", M1), (b"iti", b"", M1)]);
        }
        b'u' if a0 == b's' && a2 == b'o' => cut(&mut z, &b, 3),
        b'v' | b'z' if a0 == b'e' && a2 == b'i' => cut(&mut z, &b, 3),
        _ => {}
    }
    // Step 5.
    if b[z] == b'e' {
        let r = &b[z + 1..];
        let m = measure(r);
        if m > 1 || (m == 1 && !star_oh(r)) {
            z += 1;
        }
    }
    if measure(&b[z..]) > 1 && b[z] == b'l' && b[z + 1] == b'l' {
        z += 1;
    }
    b[z..]
        .iter()
        .take_while(|c| **c != 0)
        .copied()
        .collect::<AVec<_>>()
        .iter()
        .rev()
        .copied()
        .collect()
}

/// `copy_stemmer`: folded, and the middle of a long word dropped.
fn copy_stemmer(w: &[u8]) -> AVec<u8> {
    let mx = if w.iter().any(u8::is_ascii_digit) {
        3
    } else {
        10
    };
    let mut out: AVec<u8> = w.iter().map(u8::to_ascii_lowercase).collect();
    if w.len() > mx * 2 {
        let tail: AVec<u8> = out.iter().skip(w.len() - mx).copied().collect();
        out.truncate(mx);
        out.extend_from_slice(tail.as_slice());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(t: &Tokenizer, text: &str) -> alloc::string::String {
        let mut out = AVec::new();
        t.tokenize(text.as_bytes(), &mut |w, _, _| {
            if !out.is_empty() {
                out.push(b' ');
            }
            out.extend_from_slice(w);
            true
        });
        alloc::string::String::from_utf8(out.iter().copied().collect()).unwrap()
    }

    #[test]
    fn tokenizers_split_and_fold() {
        let simple = Tokenizer::parse(b"simple").unwrap();
        assert_eq!(
            words(&simple, "Hello, WORLD x_1 \u{c9}t"),
            "hello world x 1 \u{c9}t"
        );
        let porter = Tokenizer::parse(b"porter").unwrap();
        assert_eq!(words(&porter, "Running dogs relational"), "run dog relat");
        let uni = Tokenizer::parse(b"unicode61 \"tokenchars=-\"").unwrap();
        assert_eq!(words(&uni, "Foo-Bar \u{c9}t\u{e9}"), "foo-bar ete");
        assert!(matches!(
            Tokenizer::parse(b"nope"),
            Err(TokErr::Unknown(n)) if n.as_slice() == b"nope"
        ));
    }

    #[test]
    fn quotes_come_off() {
        assert_eq!(dequote(b"'it''s'").as_slice(), b"it's");
        assert_eq!(dequote(b"[a b]").as_slice(), b"a b");
        assert_eq!(dequote(b"plain").as_slice(), b"plain");
        assert_eq!(next_token(b"  ab, c"), Some((2, 2)));
        assert_eq!(next_token(b"  "), None);
    }
}
