//! SQL text without the engine: where a statement ends, its parameters,
//! `sqlite3_complete()`, keywords and pattern matching.

use core::ffi::{CStr, c_char, c_int, c_uint, c_void};

use crate::abi::*;
use crate::value::{NATIVE, from_utf16, wide_bytes};

/// What a stretch of SQL text is, as far as splitting it needs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Semi,
    /// Blanks and comments.
    Space,
    Word,
    /// `?`, `?N`, `:a`, `@a`, `$a`, `#a`.
    Param,
    Open,
    Close,
    Other,
}

const fn id_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

/// The token at `i` and where it ends. An unterminated string, quoted
/// name or block comment runs to the end of the text.
pub fn token(b: &[u8], i: usize) -> (Kind, usize) {
    let at = |k: usize| b.get(k).copied().unwrap_or(0);
    let run = |mut k: usize, f: fn(u8) -> bool| {
        while k < b.len() && f(b[k]) {
            k += 1;
        }
        k
    };
    match b[i] {
        b';' => (Kind::Semi, i + 1),
        b' ' | b'\t' | b'\n' | b'\r' | 0x0c => (Kind::Space, i + 1),
        b'-' if at(i + 1) == b'-' => (Kind::Space, run(i, |c| c != b'\n')),
        b'/' if at(i + 1) == b'*' && i + 2 < b.len() => {
            let end = b[i + 2..].windows(2).position(|w| w == b"*/");
            (Kind::Space, end.map_or(b.len(), |p| i + p + 4))
        }
        q @ (b'\'' | b'"' | b'`') => {
            let mut k = i + 1;
            while k < b.len() {
                if b[k] == q {
                    if at(k + 1) != q {
                        return (Kind::Other, k + 1);
                    }
                    k += 1;
                }
                k += 1;
            }
            (Kind::Other, b.len())
        }
        b'[' => {
            let end = b[i..].iter().position(|&c| c == b']');
            (Kind::Other, end.map_or(b.len(), |p| i + p + 1))
        }
        b'(' => (Kind::Open, i + 1),
        b')' => (Kind::Close, i + 1),
        b'?' => (Kind::Param, run(i + 1, |c| c.is_ascii_digit())),
        b':' | b'@' | b'$' | b'#' => {
            // (Tcl's `$a::b(c)` form is one name, as in SQLite.)
            let mut k = i + 1;
            let mut named = false;
            while k < b.len() {
                if id_char(b[k]) {
                    named = true;
                    k += 1;
                } else if b[k] == b':' && at(k + 1) == b':' {
                    k += 2;
                } else if b[k] == b'(' && named {
                    let end = run(k, |c| c != b')' && !c.is_ascii_whitespace());
                    if at(end) == b')' {
                        k = end + 1;
                    }
                    break;
                } else {
                    break;
                }
            }
            if named {
                (Kind::Param, k)
            } else {
                (Kind::Other, i + 1)
            }
        }
        b'0'..=b'9' => (Kind::Other, run(i, id_char)),
        c if id_char(c) => (Kind::Word, run(i, id_char)),
        _ => (Kind::Other, i + 1),
    }
}

/// The token classes of `sqlite3_complete()`'s state machine.
fn class(kind: Kind, w: &[u8]) -> usize {
    let is = |k: &str| w.eq_ignore_ascii_case(k.as_bytes());
    match kind {
        Kind::Semi => 0,
        Kind::Space => 1,
        Kind::Word if is("explain") => 3,
        Kind::Word if is("create") => 4,
        Kind::Word if is("temp") || is("temporary") => 5,
        Kind::Word if is("trigger") => 6,
        Kind::Word if is("end") => 7,
        _ => 2,
    }
}

/// The transitions of the pin's `sqlite3_incomplete()`: state 1 is a
/// complete statement, 5 to 7 the body of a CREATE TRIGGER.
const TRANS: [[u8; 8]; 8] = [
    [1, 0, 2, 3, 4, 2, 2, 2],
    [1, 1, 2, 3, 4, 2, 2, 2],
    [1, 2, 2, 2, 2, 2, 2, 2],
    [1, 3, 3, 2, 4, 2, 2, 2],
    [1, 4, 2, 2, 2, 4, 5, 2],
    [6, 5, 5, 5, 5, 5, 5, 5],
    [6, 6, 5, 5, 5, 5, 5, 7],
    [1, 7, 5, 5, 5, 5, 5, 5],
];

/// The first statement of `sql`: where its first token starts and where
/// it ends, past its `;`. `None` when there is only blank space, comments
/// and stray `;`.
pub fn first_statement(sql: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    let mut start = None;
    let mut state = 0;
    while i < sql.len() {
        let (kind, end) = token(sql, i);
        if start.is_none() && !matches!(kind, Kind::Semi | Kind::Space) {
            start = Some(i);
        }
        if let Some(s) = start {
            state = TRANS[usize::from(state)][class(kind, &sql[i..end])];
            if kind == Kind::Semi && state == 1 {
                return Some((s, end));
            }
        }
        i = end;
    }
    start.map(|s| (s, sql.len()))
}

/// The words of a statement outside parentheses, upper-cased.
pub fn top_words(sql: &[u8]) -> impl Iterator<Item = String> {
    let mut i = 0;
    let mut depth = 0usize;
    core::iter::from_fn(move || {
        while i < sql.len() {
            let (kind, end) = token(sql, i);
            let w = &sql[i..end];
            i = end;
            match kind {
                Kind::Open => depth += 1,
                Kind::Close => depth = depth.saturating_sub(1),
                Kind::Word if depth == 0 => {
                    return Some(String::from_utf8_lossy(w).to_ascii_uppercase());
                }
                _ => {}
            }
        }
        None
    })
}

/// The state `sqlite3_incomplete()` returns for `sql`.
fn incomplete(sql: &[u8]) -> i64 {
    // (The pin's codes for each state: a statement, a CREATE TRIGGER
    // body, and one just past a `;` in it.)
    const CODE: [i64; 8] = [0, 0, 1, 1, 1, 3, 2, 1];
    let (mut i, mut state, mut paren, mut pending) = (0, 0u8, 0i32, 0u8);
    while i < sql.len() {
        let (kind, end) = token(sql, i);
        // Whether the token was cut off by the end of the text.
        let cut = end == sql.len();
        let last = sql[end - 1];
        pending = match sql[i] {
            b'-' if kind == Kind::Space && cut && last != b'\n' => b'-',
            b'/' if kind == Kind::Space && !sql[i + 2..end].ends_with(b"*/") => b'/',
            b'[' if last != b']' => b']',
            q @ (b'\'' | b'"' | b'`')
                if cut && sql[i..end].iter().filter(|&&c| c == q).count() % 2 == 1 =>
            {
                q
            }
            _ => 0,
        };
        if pending != 0 {
            break;
        }
        match kind {
            Kind::Open => paren += 1,
            Kind::Close => paren -= 1,
            _ => {}
        }
        // (`$a(b)` is one parameter here and four tokens there, with the
        // same result.)
        state = TRANS[usize::from(state)][class(kind, &sql[i..end])];
        i = end;
    }
    if state == 0 && pending == 0 {
        return i64::from(SQLITE_EMPTY);
    }
    if state == 1 {
        paren = 0;
    }
    (i64::from(paren) << 32)
        | (i64::from(pending) << 16)
        | (CODE[usize::from(state)] << 8)
        | i64::from(state > 1 || pending != 0)
}

/// # Safety
///
/// `sql` is a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_incomplete(sql: *const c_char) -> i64 {
    if sql.is_null() {
        return i64::from(SQLITE_MISUSE);
    }
    // SAFETY: the caller's promise.
    incomplete(unsafe { CStr::from_ptr(sql) }.to_bytes())
}

/// Whether `sql` ends in a complete statement.
///
/// # Safety
///
/// `sql` is a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_complete(sql: *const c_char) -> c_int {
    // SAFETY: the caller's promise.
    unsafe { sqlite3_incomplete(sql) == 0 }.into()
}

/// # Safety
///
/// `sql` is a UTF-16 string ending in a zero unit.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_complete16(sql: *const c_void) -> c_int {
    if sql.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: the caller's promise.
    let t = from_utf16(unsafe { wide_bytes(sql) }, NATIVE, false);
    c_int::from(incomplete(&t) == 0)
}

/// SQLite's keywords, in the order `sqlite3_keyword_name()` numbers them.
const KEYWORDS: &str = "REINDEX INDEXED INDEX DESC ESCAPE EACH CHECK KEY BEFORE FOREIGN FOR IGNORE REGEXP EXPLAIN INSTEAD ADD DATABASE AS SELECT TABLE LEFT THEN END DEFERRABLE ELSE EXCLUDE DELETE TEMPORARY TEMP OR ISNULL NULLS SAVEPOINT INTERSECT TIES NOTNULL NOT NO NULL LIKE EXCEPT TRANSACTION ACTION ON NATURAL ALTER RAISE EXCLUSIVE EXISTS CONSTRAINT INTO OFFSET OF SET TRIGGER RANGE GENERATED DETACH HAVING GLOB BEGIN INNER REFERENCES UNIQUE QUERY WITHOUT WITH OUTER RELEASE ATTACH BETWEEN NOTHING GROUPS GROUP CASCADE ASC DEFAULT CASE COLLATE CREATE CURRENT_DATE IMMEDIATE JOIN INSERT MATCH PLAN ANALYZE PRAGMA MATERIALIZED DEFERRED DISTINCT IS UPDATE VALUES VIRTUAL ALWAYS WHEN WHERE RECURSIVE ABORT AFTER RENAME AND DROP PARTITION AUTOINCREMENT TO IN CAST COLUMN COMMIT CONFLICT CROSS CURRENT_TIMESTAMP CURRENT_TIME CURRENT PRECEDING FAIL LAST FILTER REPLACE FIRST FOLLOWING FROM FULL LIMIT IF ORDER RESTRICT OTHERS OVER RETURNING RIGHT ROLLBACK ROWS ROW UNBOUNDED UNION USING VACUUM VIEW WINDOW DO BY INITIALLY ALL PRIMARY";

#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_keyword_count() -> c_int {
    KEYWORDS.split(' ').count() as c_int
}

/// The `n`-th keyword, not NUL-terminated.
///
/// # Safety
///
/// `name` and `len` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_keyword_name(
    n: c_int,
    name: *mut *const c_char,
    len: *mut c_int,
) -> c_int {
    let Some(k) = usize::try_from(n)
        .ok()
        .and_then(|n| KEYWORDS.split(' ').nth(n))
    else {
        return SQLITE_ERROR;
    };
    // SAFETY: the caller's promise.
    unsafe {
        name.write(k.as_ptr().cast());
        len.write(k.len() as c_int);
    }
    SQLITE_OK
}

/// # Safety
///
/// `z` holds `n` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_keyword_check(z: *const c_char, n: c_int) -> c_int {
    let Ok(n) = usize::try_from(n) else { return 0 };
    // SAFETY: the caller's promise.
    let w = unsafe { core::slice::from_raw_parts(z.cast::<u8>(), n) };
    c_int::from(
        KEYWORDS
            .split(' ')
            .any(|k| k.as_bytes().eq_ignore_ascii_case(w)),
    )
}

/// The difference of the first bytes that differ, ASCII case ignored.
unsafe fn compare(a: *const c_char, b: *const c_char, n: usize) -> c_int {
    // SAFETY: the scan stops at the first NUL or after `n` bytes.
    unsafe {
        for i in 0..n {
            let x = (a.add(i).read() as u8).to_ascii_lowercase();
            let y = (b.add(i).read() as u8).to_ascii_lowercase();
            if x != y || x == 0 {
                return c_int::from(x) - c_int::from(y);
            }
        }
    }
    0
}

/// # Safety
///
/// `a` and `b` are null or C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stricmp(a: *const c_char, b: *const c_char) -> c_int {
    // SAFETY: the caller's promise.
    unsafe { sqlite3_strnicmp(a, b, c_int::MAX) }
}

/// # Safety
///
/// `a` and `b` are null or readable to their NUL or for `n` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_strnicmp(a: *const c_char, b: *const c_char, n: c_int) -> c_int {
    if a.is_null() {
        return if b.is_null() { 0 } else { -1 };
    }
    if b.is_null() {
        return 1;
    }
    // SAFETY: the caller's promise.
    unsafe { compare(a, b, usize::try_from(n).unwrap_or(0)) }
}

/// The pin's `patternCompare()`: whether `s` matches `p`, by GLOB's
/// rules or (`like`) by LIKE's, with the escape character `esc`: 0 when
/// it does, 2 when it fails past a `*` or `%`, else 1.
fn compare_pattern(p: &[char], s: &[char], like: bool, esc: Option<char>) -> c_int {
    let (many, one) = if like { ('%', '_') } else { ('*', '?') };
    let (mut i, mut j) = (0, 0);
    // Where to resume after a mismatch: the pattern past the last
    // wildcard, and the next text position it may cover.
    let mut back: Option<(usize, usize)> = None;
    loop {
        let step = match p.get(i) {
            None => (j == s.len()).then_some((i, j)),
            Some(&c) if c == many && esc != Some(c) => {
                back = Some((i + 1, j));
                i += 1;
                continue;
            }
            Some(&c) => {
                if esc == Some(c) {
                    // (A pattern that ends in the escape never matches.)
                    match (p.get(i + 1), s.get(j)) {
                        (Some(e), Some(t)) if e.eq_ignore_ascii_case(t) => Some((i + 2, j + 1)),
                        (None, _) => return if back.is_some() { 2 } else { 1 },
                        _ => None,
                    }
                } else if c == '[' && !like {
                    s.get(j)
                        .and_then(|&t| set_matches(p, i + 1, t))
                        .map(|i| (i, j + 1))
                } else {
                    s.get(j)
                        .filter(|&&t| c == one || c == t || (like && c.eq_ignore_ascii_case(&t)))
                        .map(|_| (i + 1, j + 1))
                }
            }
        };
        match step {
            Some((a, b)) if a == p.len() && b == s.len() => return 0,
            Some((a, b)) if a != i || b != j => (i, j) = (a, b),
            _ => match back {
                Some((bi, bj)) if bj < s.len() => {
                    back = Some((bi, bj + 1));
                    (i, j) = (bi, bj + 1);
                }
                Some(_) => return 2,
                None => return 1,
            },
        }
    }
}

/// GLOB's `[...]` whose content starts at `i`: the index past its `]`
/// when it holds `c`.
fn set_matches(p: &[char], mut i: usize, c: char) -> Option<usize> {
    let invert = p.get(i) == Some(&'^');
    i += usize::from(invert);
    let mut seen = false;
    let mut prior = None;
    if p.get(i) == Some(&']') {
        seen = c == ']';
        i += 1;
    }
    loop {
        match *p.get(i)? {
            ']' => break,
            '-' if prior.is_some() && p.get(i + 1).is_some_and(|&n| n != ']') => {
                i += 1;
                seen |= prior.is_some_and(|a| a <= c) && c <= p[i];
                prior = None;
            }
            x => {
                seen |= x == c;
                prior = Some(x);
            }
        }
        i += 1;
    }
    (seen != invert).then_some(i + 1)
}

unsafe fn chars(z: *const c_char) -> Vec<char> {
    // SAFETY: the callers pass C strings.
    String::from_utf8_lossy(unsafe { CStr::from_ptr(z) }.to_bytes())
        .chars()
        .collect()
}

/// 0 when `s` matches the GLOB pattern.
///
/// # Safety
///
/// `glob` and `s` are null or C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_strglob(glob: *const c_char, s: *const c_char) -> c_int {
    if glob.is_null() || s.is_null() {
        return c_int::from(glob != s);
    }
    // SAFETY: the caller's promise.
    let (p, s) = unsafe { (chars(glob), chars(s)) };
    compare_pattern(&p, &s, false, None)
}

/// 0 when `s` matches the LIKE pattern, `esc` (0 for none) escaping.
///
/// # Safety
///
/// `like` and `s` are null or C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_strlike(
    like: *const c_char,
    s: *const c_char,
    esc: c_uint,
) -> c_int {
    if like.is_null() || s.is_null() {
        return c_int::from(like != s);
    }
    // SAFETY: the caller's promise.
    let (p, s) = unsafe { (chars(like), chars(s)) };
    let esc = char::from_u32(esc).filter(|&c| c != '\0');
    compare_pattern(&p, &s, true, esc)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(sql: &str) -> Option<(&str, &str)> {
        first_statement(sql.as_bytes()).map(|(s, e)| (&sql[s..e], &sql[e..]))
    }

    #[test]
    fn the_first_statement_ends_at_its_semicolon() {
        assert_eq!(
            split("SELECT 1; SELECT 2"),
            Some(("SELECT 1;", " SELECT 2"))
        );
        assert_eq!(split(" ;; -- x\n SELECT 1"), Some(("SELECT 1", "")));
        assert_eq!(split("SELECT ';' ; x"), Some(("SELECT ';' ;", " x")));
        assert_eq!(
            split("SELECT 'a''; b'; x"),
            Some(("SELECT 'a''; b';", " x"))
        );
        assert_eq!(
            split("SELECT /* ; */ 1; x"),
            Some(("SELECT /* ; */ 1;", " x"))
        );
        assert_eq!(split(" -- only a comment"), None);
        assert_eq!(split(";;"), None);
        assert_eq!(split(""), None);
    }

    #[test]
    fn a_trigger_body_keeps_its_semicolons() {
        let t = "CREATE TEMP TRIGGER r AFTER INSERT ON t BEGIN SELECT CASE 1 WHEN 1 THEN 2 END; SELECT 2; END;";
        assert_eq!(split(&format!("{t} SELECT 3")), Some((t, " SELECT 3")));
        // `trigger` as a name starts no body.
        assert_eq!(
            split("CREATE TABLE trigger(a); x"),
            Some(("CREATE TABLE trigger(a);", " x"))
        );
    }

    #[test]
    fn parameters_are_tokens() {
        let kinds = |s: &str| {
            let (b, mut i, mut out) = (s.as_bytes(), 0, vec![]);
            while i < b.len() {
                let (k, e) = token(b, i);
                if k == Kind::Param {
                    out.push(s[i..e].to_owned());
                }
                i = e;
            }
            out
        };
        assert_eq!(
            kinds("? ?12 :a @b $c::d(e) 'x?' a$b"),
            ["?", "?12", ":a", "@b", "$c::d(e)"]
        );
    }

    #[test]
    fn patterns_match_as_glob_and_like() {
        let m = |p: &str, s: &str, like, esc| {
            let (p, s): (Vec<_>, Vec<_>) = (p.chars().collect(), s.chars().collect());
            compare_pattern(&p, &s, like, esc) == 0
        };
        assert!(m("a*c", "abbc", false, None));
        assert!(!m("a*c", "abbd", false, None));
        assert!(m("*[a-c]?", "xxbz", false, None));
        assert!(!m("[^a-c]", "b", false, None));
        assert!(m("[]]", "]", false, None));
        assert!(m("", "", false, None) && !m("", "a", false, None));
        assert!(m("*", "", false, None) && m("**", "abc", false, None));
        assert!(m("A%c", "aXXC", true, None));
        assert!(m("10\\%", "10%", true, Some('\\')));
        assert!(!m("10\\%", "10x", true, Some('\\')));
        assert!(!m("a\\", "a", true, Some('\\')));
    }
}
