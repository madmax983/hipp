//! The fts3 / fts4 query language (`fts3_expr.c`), in the form the
//! pin's build reads: no `SQLITE_ENABLE_FTS3_PARENTHESIS`, so a space
//! is AND, `-term` excludes, and only `OR` and `NEAR[/n]` are
//! keywords.

use super::config::read_int;
use super::tok::Tokenizer;
use crate::arena::AVec;

/// `SQLITE_FTS3_MAX_EXPR_DEPTH`.
const MAX_DEPTH: usize = 12;

/// One token of a phrase.
#[derive(Debug, Clone)]
pub struct Token {
    pub text: AVec<u8>,
    /// `term*`.
    pub prefix: bool,
    /// `^term`: at the start of the column.
    pub first: bool,
}

/// A node of the query tree.
#[derive(Debug, Clone)]
pub enum Kind {
    /// The tokens, and the column they must be in (the column count
    /// for any).
    Phrase(AVec<Token>, usize),
    /// `NEAR/n`.
    Near(i32),
    Not,
    And,
    Or,
}

#[derive(Debug, Clone)]
pub struct Node {
    pub kind: Kind,
    pub parent: Option<usize>,
    /// The operands (`None` for a phrase).
    pub kids: Option<(usize, usize)>,
}

/// A parsed query.
#[derive(Debug, Clone)]
pub struct Expr {
    pub nodes: AVec<Node>,
    pub root: usize,
}

/// Why a query was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExprErr {
    /// "malformed MATCH expression: [%s]".
    Syntax,
    /// "FTS expression tree is too large (maximum depth 12)".
    TooLarge,
}

/// What `getNextNode` found.
enum Item {
    Phrase(AVec<Token>, usize, bool),
    Op(Kind),
    /// Text with no token in it.
    Nothing,
}

const fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

struct Parser<'a> {
    tok: &'a Tokenizer,
    cols: &'a [AVec<u8>],
    fts4: bool,
    col: usize,
}

impl Parser<'_> {
    /// `getNextToken`: the item and the bytes it takes, `None` when
    /// the query ends.
    fn token(&self, col: usize, z: &[u8]) -> Option<(Item, usize)> {
        let barred = |n: usize| z.iter().take(n).position(|c| *c == b'"');
        let Some((text, mut start, mut end)) = self.tok.first(z) else {
            if z.is_empty() {
                return None;
            }
            return Some((Item::Nothing, barred(z.len()).unwrap_or(z.len())));
        };
        if let Some(b) = barred(end) {
            return self.token(col, &z[..b]);
        }
        let prefix = z.get(end) == Some(&b'*');
        end += usize::from(prefix);
        let (mut not, mut first) = (false, false);
        while start > 0 {
            match z[start - 1] {
                b'-' => not = true,
                b'^' if self.fts4 => first = true,
                _ => break,
            }
            start -= 1;
        }
        let mut toks = AVec::new();
        toks.push(Token {
            text,
            prefix,
            first,
        });
        Some((Item::Phrase(toks, col, not), end))
    }

    /// `getNextNode`.
    fn node(&self, z: &[u8]) -> Result<Option<(Item, usize)>, ExprErr> {
        let skip = z.iter().take_while(|c| is_space(**c)).count();
        let s = &z[skip..];
        if s.is_empty() {
            return Ok(None);
        }
        for (word, near) in [(&b"OR"[..], false), (b"NEAR", true)] {
            if !s.starts_with(word) {
                continue;
            }
            let mut n = word.len();
            let mut dist = 10;
            if near
                && s.get(4) == Some(&b'/')
                && s.get(5).is_some_and(u8::is_ascii_digit)
                && let Some((v, k)) = read_int(s, 5)
            {
                n += 1 + k;
                dist = v.min(1_000_000_000);
            }
            let next = s.get(n).copied().unwrap_or(0);
            if is_space(next) || matches!(next, b'"' | b'(' | b')' | 0) {
                let op = if near { Kind::Near(dist) } else { Kind::Or };
                return Ok(Some((Item::Op(op), skip + n)));
            }
        }
        if s[0] == b'"' {
            let Some(e) = s[1..].iter().position(|c| *c == b'"') else {
                return Err(ExprErr::Syntax);
            };
            let body = &s[1..=e];
            let mut toks = AVec::new();
            self.tok.tokenize(body, &mut |t, a, b| {
                let mut text = AVec::new();
                text.extend_from_slice(t);
                toks.push(Token {
                    text,
                    prefix: body.get(b) == Some(&b'*'),
                    first: a > 0 && body[a - 1] == b'^',
                });
                true
            });
            return Ok(Some((Item::Phrase(toks, self.col, false), skip + e + 2)));
        }
        let mut col = self.col;
        let mut n = 0;
        for (i, c) in self.cols.iter().enumerate() {
            let l = c.len();
            if s.get(l) == Some(&b':') && s[..l].eq_ignore_ascii_case(c.as_slice()) {
                col = i;
                n = skip + l + 1;
                break;
            }
        }
        Ok(self.token(col, &z[n..]).map(|(i, k)| (i, n + k)))
    }
}

impl Expr {
    fn add(&mut self, kind: Kind) -> usize {
        self.nodes.push(Node {
            kind,
            parent: None,
            kids: None,
        });
        self.nodes.len() - 1
    }

    fn link(&mut self, p: usize, l: usize, r: usize) {
        self.nodes[p].kids = Some((l, r));
        self.nodes[l].parent = Some(p);
        self.nodes[r].parent = Some(p);
    }

    /// `sqlite3Fts3ExprParse`: the query `z` over columns `cols`,
    /// whose terms search column `col` unless they name one. `None`
    /// for a query with no terms (it matches nothing).
    ///
    /// # Errors
    /// A query the pin refuses.
    pub fn parse(
        z: &[u8],
        tok: &Tokenizer,
        cols: &[AVec<u8>],
        fts4: bool,
        col: usize,
    ) -> Result<Option<Self>, ExprErr> {
        let z = z.split(|c| *c == 0).next().unwrap_or(&[]);
        let p = Parser {
            tok,
            cols,
            fts4,
            col,
        };
        let mut e = Self {
            nodes: AVec::new(),
            root: 0,
        };
        // Operators bind NEAR, OR, AND (tightest first): a stack of
        // open operators, each with its left operand, and the operand
        // to their right.
        let mut ops: AVec<(Kind, usize)> = AVec::new();
        let mut last: Option<usize> = None;
        let mut nots: AVec<usize> = AVec::new();
        let prec = |k: &Kind| match k {
            Kind::Near(_) => 1,
            Kind::Or => 2,
            _ => 3,
        };
        // Close the operators that bind at least as tightly as `lim`.
        let reduce = |e: &mut Self, ops: &mut AVec<(Kind, usize)>, mut r: usize, lim: u8| {
            while ops.as_slice().last().is_some_and(|o| prec(&o.0) <= lim) {
                if let Some((k, l)) = ops.pop() {
                    let n = e.add(k);
                    e.link(n, l, r);
                    r = n;
                }
            }
            r
        };
        let mut at = 0;
        while let Some((item, n)) = p.node(&z[at..])? {
            at += n;
            match item {
                Item::Nothing => {}
                Item::Phrase(t, c, true) => {
                    let n = e.add(Kind::Phrase(t, c));
                    nots.push(n);
                }
                Item::Phrase(t, c, false) => {
                    let n = e.add(Kind::Phrase(t, c));
                    if let Some(l) = last.take() {
                        let l = reduce(&mut e, &mut ops, l, 3);
                        ops.push((Kind::And, l));
                    }
                    last = Some(n);
                }
                Item::Op(k) => {
                    let Some(l) = last.take() else {
                        return Err(ExprErr::Syntax);
                    };
                    let l = reduce(&mut e, &mut ops, l, prec(&k));
                    ops.push((k, l));
                }
            }
        }
        let mut root = match last {
            Some(l) => Some(reduce(&mut e, &mut ops, l, 3)),
            None if !ops.is_empty() => return Err(ExprErr::Syntax),
            None => None,
        };
        // Every excluded term wraps the whole query, the first
        // innermost.
        for n in nots.iter() {
            let l = root.ok_or(ExprErr::Syntax)?;
            let p = e.add(Kind::Not);
            e.link(p, l, *n);
            root = Some(p);
        }
        let Some(root) = root else {
            return Ok(None);
        };
        e.root = e.balance(root, MAX_DEPTH)?;
        e.nodes[e.root].parent = None;
        if e.depth_over(e.root, MAX_DEPTH) {
            return Err(ExprErr::TooLarge);
        }
        Ok(Some(e))
    }

    /// `fts3ExprBalance`: AND and OR chains into balanced trees.
    fn balance(&mut self, n: usize, max: usize) -> Result<usize, ExprErr> {
        if max == 0 {
            return Err(ExprErr::Syntax);
        }
        let or = match self.nodes[n].kind {
            Kind::Or => true,
            Kind::And => false,
            Kind::Not => {
                if let Some((l, r)) = self.nodes[n].kids {
                    let l = self.balance(l, max - 1)?;
                    let r = self.balance(r, max - 1)?;
                    self.link(n, l, r);
                }
                return Ok(n);
            }
            _ => return Ok(n),
        };
        let same = |k: &Kind| {
            if or {
                matches!(k, Kind::Or)
            } else {
                matches!(k, Kind::And)
            }
        };
        // The operands left to right; slot i holds a full tree of
        // 2^i of them.
        let mut slots: [Option<usize>; MAX_DEPTH] = [None; MAX_DEPTH];
        let mut free = AVec::new();
        let mut todo = AVec::new();
        todo.push(n);
        while let Some(x) = todo.pop() {
            if same(&self.nodes[x].kind)
                && let Some((l, r)) = self.nodes[x].kids
            {
                free.push(x);
                todo.push(r);
                todo.push(l);
                continue;
            }
            let mut t = Some(self.balance(x, max - 1)?);
            for s in slots.iter_mut().take(max) {
                let Some(r) = t.take() else { break };
                match s.take() {
                    None => *s = Some(r),
                    Some(l) => {
                        // (An operator is always free: there is one
                        // fewer than operands.)
                        let p = free.pop().ok_or(ExprErr::Syntax)?;
                        self.link(p, l, r);
                        t = Some(p);
                    }
                }
            }
            if t.is_some() {
                return Err(ExprErr::TooLarge);
            }
        }
        let mut out: Option<usize> = None;
        for l in slots.iter().flatten() {
            out = Some(match out {
                None => *l,
                Some(r) => {
                    let p = free.pop().ok_or(ExprErr::Syntax)?;
                    self.link(p, *l, r);
                    p
                }
            });
        }
        out.ok_or(ExprErr::Syntax)
    }

    /// Whether the tree under `n` has more than `max + 1` levels.
    fn depth_over(&self, n: usize, max: usize) -> bool {
        self.nodes[n].kids.is_some_and(|(l, r)| {
            max == 0 || self.depth_over(l, max - 1) || self.depth_over(r, max - 1)
        })
    }

    /// The phrases in the order the auxiliary functions number them:
    /// left to right, without those excluded (`sqlite3Fts3ExprIterate`).
    #[must_use]
    pub fn phrases(&self, from: usize) -> AVec<usize> {
        let mut out = AVec::new();
        let mut todo = AVec::new();
        todo.push(from);
        while let Some(n) = todo.pop() {
            match (self.nodes[n].kids, &self.nodes[n].kind) {
                (Some((l, _)), Kind::Not) => todo.push(l),
                (Some((l, r)), _) => {
                    todo.push(r);
                    todo.push(l);
                }
                (None, _) => out.push(n),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(q: &str) -> Result<Option<Expr>, ExprErr> {
        let cols: AVec<AVec<u8>> = [&b"a"[..], b"b"]
            .iter()
            .map(|c| c.iter().copied().collect())
            .collect();
        let tok = Tokenizer::parse(b"simple").unwrap_or_else(|_| unreachable!());
        Expr::parse(q.as_bytes(), &tok, cols.as_slice(), true, 2)
    }

    #[test]
    fn the_enhanced_syntax_parses() {
        let e = parse("a:one OR \"two thr*\" NEAR/3 four").unwrap().unwrap();
        assert!(matches!(e.nodes[e.root].kind, Kind::Or));
        let p = e.phrases(e.root);
        assert_eq!(p.len(), 3);
        assert!(matches!(&e.nodes[p[0]].kind, Kind::Phrase(t, 0) if t.len() == 1));
        assert!(matches!(&e.nodes[p[1]].kind, Kind::Phrase(t, 2) if t.len() == 2 && t[1].prefix));
        assert!(matches!(
            e.nodes[e.nodes[p[2]].parent.unwrap()].kind,
            Kind::Near(3)
        ));
        assert!(parse("").unwrap().is_none());
    }

    #[test]
    fn malformed_and_too_deep_are_refused() {
        for q in ["\"one", "one OR OR two", "-run"] {
            assert!(matches!(parse(q), Err(ExprErr::Syntax)), "{q}");
        }
        let wide = (0..5000).fold(alloc::string::String::from("x"), |s, _| s + " OR x");
        let deep = alloc::format!("{}x{}", "(".repeat(5000), ")".repeat(5000));
        assert!(matches!(parse(&wide), Err(ExprErr::TooLarge)));
        // (Parentheses alone add no depth, as in the pin.)
        assert!(matches!(parse(&deep), Ok(Some(_))));
    }
}
