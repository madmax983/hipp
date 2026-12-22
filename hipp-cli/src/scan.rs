//! Where a statement ends in the shell's input: the quick look at each
//! line that says whether the text gathered so far may be complete.

/// The quick scan of one input line (the pin's `quickscan`): whether
/// it leaves the text inside a string, quoted name or block comment,
/// whether it holds anything but blanks and comments, and whether it
/// ends (before blanks and comments) on a `;`.
#[derive(Clone, Copy, Default)]
pub struct Scan {
    wait: u8,
    dark: bool,
    semi: bool,
}

impl Scan {
    pub fn line(mut self, b: &[u8]) -> Scan {
        let mut i = 0;
        while i < b.len() {
            if self.wait != 0 {
                let c = b[i];
                i += 1;
                if self.wait == b'*' {
                    if c == b'*' && b.get(i) == Some(&b'/') {
                        i += 1;
                        self.wait = 0;
                    }
                } else if c == self.wait {
                    if self.wait != b']' && b.get(i) == Some(&self.wait) {
                        i += 1;
                    } else {
                        self.wait = 0;
                    }
                }
                continue;
            }
            let c = b[i];
            i += 1;
            match c {
                c if c.is_ascii_whitespace() => {}
                b'-' if b.get(i) == Some(&b'-') => return self,
                b';' => self.semi = true,
                b'/' if b.get(i) == Some(&b'*') => {
                    i += 1;
                    self.wait = b'*';
                }
                b'[' => {
                    self.wait = b']';
                    self.dark = true;
                    self.semi = false;
                }
                b'`' | b'\'' | b'"' => {
                    self.wait = c;
                    self.dark = true;
                    self.semi = false;
                }
                _ => {
                    self.dark = true;
                    self.semi = false;
                }
            }
        }
        self
    }

    /// Nothing but blanks and comments, outside any of them.
    pub fn white(&self) -> bool {
        self.wait == 0 && !self.dark && !self.semi
    }

    /// Ends on a `;`, outside any string or comment.
    pub fn semi_term(&self) -> bool {
        self.wait == 0 && self.semi
    }
}

/// Whether a chunk of SQL ends its last statement (only blanks and
/// comments after the last `;`; a trigger's body taken whole).
pub fn complete(sql: &[u8]) -> bool {
    let (stmts, done) = crate::split_script(&String::from_utf8_lossy(sql));
    done || stmts.last().is_some_and(|s| crate::no_sql(s))
}

/// What `sql` still needs to end (`sqlite3_incomplete`): the end of its
/// string, name or comment, its `)`s and its `;`.
pub fn completion(sql: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut open = 0i64;
    let mut i = 0;
    let mut empty = true;
    let mut pending = 0;
    while let Some(&c) = sql.get(i) {
        let rest = &sql[i + 1..];
        let close: &[u8] = match c {
            b'\'' | b'"' | b'`' => &sql[i..=i],
            b'[' => b"]",
            b'-' if rest.first() == Some(&b'-') => b"\n",
            b'/' if rest.first() == Some(&b'*') => b"*/",
            _ => b"",
        };
        if close.is_empty() {
            i += 1;
        } else {
            let from = i + if close == b"*/" { 2 } else { 1 };
            let end = sql[from..].windows(close.len()).position(|w| w == close);
            let Some(end) = end else {
                pending = c;
                empty &= matches!(c, b'-' | b'/');
                if c != b'-' {
                    out.extend_from_slice(close);
                }
                break;
            };
            i = from + end + close.len();
        }
        match c {
            b'(' => open += 1,
            b')' => open -= 1,
            _ => {}
        }
        empty &= matches!(close, b"\n" | b"*/") || close.is_empty() && c.is_ascii_whitespace();
    }
    out.resize(out.len() + usize::try_from(open).unwrap_or(0), b')');
    // (A trigger's body needs its END too: try the endings in turn.)
    let ends = |tail: &[u8]| {
        let mut whole = sql.to_vec();
        if pending == b'-' {
            whole.push(b'\n');
        }
        whole.extend_from_slice(&out);
        whole.extend_from_slice(tail);
        complete(&whole)
    };
    if !empty && !ends(b"") {
        let tails = [&b";"[..], b"END;", b";END;"];
        if let Some(t) = tails.iter().find(|t| ends(t)) {
            out.extend_from_slice(t);
        }
    }
    out
}

/// SQL as text. hipp prepares UTF-8 only: a string that is not is
/// written as the cast of its bytes, `(+CAST(x'ff' AS TEXT))` (the `+`
/// leaves it without an affinity, like the string). Where that would
/// change what is stored or shown, a schema or, with `named`, the name of
/// a result column that has no `AS`, and for anything but a string, an
/// error.
pub fn text(sql: &[u8], named: bool) -> Result<std::borrow::Cow<'_, str>, String> {
    use std::borrow::Cow;
    if let Ok(s) = std::str::from_utf8(sql) {
        return Ok(Cow::Borrowed(s));
    }
    let refused = || Err("text that is not UTF-8 is not supported by hipp here".to_string());
    let mut out = String::new();
    let mut i = 0;
    // Whether a result column's text is being read, and in how many `(`.
    let (mut result, mut deep) = (false, 0i32);
    while let Some(&c) = sql.get(i) {
        let find = |from: usize, end: &[u8]| {
            sql[from..]
                .windows(end.len())
                .position(|w| w == end)
                .map_or(sql.len(), |k| from + k + end.len())
        };
        let next = sql.get(i + 1);
        let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80;
        let end = match c {
            b'\'' => {
                let mut end = find(i + 1, b"'");
                while sql.get(end) == Some(&b'\'') {
                    end = find(end + 1, b"'");
                }
                end
            }
            b'"' | b'`' => find(i + 1, &[c]),
            b'[' => find(i, b"]"),
            b'-' if next == Some(&b'-') => find(i, b"\n"),
            b'/' if next == Some(&b'*') => find(i + 2, b"*/"),
            c if word(c) => i + sql[i..].iter().take_while(|c| word(**c)).count(),
            _ => i + 1,
        };
        let token = &sql[i..end];
        i = end;
        match std::str::from_utf8(token) {
            Ok(t) => {
                let is = |w: &str| t.eq_ignore_ascii_case(w);
                if is("CREATE") || is("ALTER") {
                    return refused();
                }
                match c {
                    b'(' => deep += 1,
                    b')' => deep -= 1,
                    b';' => (result, deep) = (false, 0),
                    _ if is("SELECT") || is("RETURNING") => result = true,
                    _ if is("FROM") && deep == 0 => result = false,
                    _ => {}
                }
                out.push_str(t);
            }
            Err(_) if c == b'\'' && token.len() > 1 && token.ends_with(b"'") => {
                let after = sql[i..].trim_ascii_start();
                let has_name = deep == 0
                    && after
                        .get(..2)
                        .is_some_and(|w| w.eq_ignore_ascii_case(b"AS"))
                    && !after.get(2).copied().is_some_and(word);
                if named && result && !has_name {
                    return refused();
                }
                let mut hex = String::new();
                let mut inner = token[1..token.len() - 1].iter();
                while let Some(b) = inner.next() {
                    if *b == b'\'' {
                        inner.next();
                    }
                    hex.push_str(&format!("{b:02x}"));
                }
                out.push_str(&format!("(+CAST(x'{hex}' AS TEXT))"));
            }
            Err(_) if c == b'-' || c == b'/' => out.push_str(&String::from_utf8_lossy(token)),
            Err(_) => return refused(),
        }
    }
    Ok(Cow::Owned(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completions() {
        let shown = |s: &str| String::from_utf8(completion(s.as_bytes())).unwrap();
        for (sql, want) in [
            ("SELECT 1", ";"),
            ("SELECT (1, (2", "));"),
            ("SELECT 'a", "';"),
            ("SELECT [a", "];"),
            ("SELECT 1 -- x", ";"),
            ("SELECT 1 /* x", "*/;"),
            ("SELECT 1;", ""),
            ("", ""),
            ("CREATE TRIGGER t BEGIN SELECT 1;", "END;"),
            ("CREATE TRIGGER t BEGIN SELECT 1", ";END;"),
        ] {
            assert_eq!(shown(sql), want, "{sql}");
        }
    }

    #[test]
    fn strings_that_are_not_utf8_become_casts() {
        let sql = b"INSERT INTO t VALUES('a''\xff', 'b') -- \xfe";
        assert_eq!(
            text(sql, true).unwrap(),
            "INSERT INTO t VALUES((+CAST(x'6127ff' AS TEXT)), 'b') -- \u{fffd}"
        );
        assert!(text(b"SELECT '\xff'", false).is_ok());
        assert!(text(b"SELECT '\xff'", true).is_err());
        for (sql, named) in [
            (&b"SELECT '\xff' AS a, 2"[..], true),
            (b"SELECT a FROM t WHERE b = '\xff'", true),
            (b"SELECT 1; INSERT INTO t VALUES('\xff')", true),
            (b"SELECT '\xff' ASC", false),
            (b"SELECT ('\xff' AS a)", false),
            (b"SELECT (SELECT 1 FROM t WHERE b = '\xff')", false),
        ] {
            assert_eq!(text(sql, true).is_ok(), named, "{sql:?}");
        }
        assert!(text(b"CREATE TABLE t(a DEFAULT '\xff')", false).is_err());
        assert!(text(b"SELECT 1 AS \"\xff\"", false).is_err());
    }
}
