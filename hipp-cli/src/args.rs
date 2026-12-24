//! A dot-command's words: how the pin's shell splits a line into them,
//! reads numbers and booleans from them, and points at the one that is
//! wrong (`parseDotCmdArgs`, `integerValue`, `booleanValue` and
//! `dotCmdError` of SQLite 3.54.1's `shell.c`).

/// The words of a dot-command line, blank-separated after the leading
/// `.` (so `. print x` is `.print x`, and a line of only `.` has none);
/// a word starting with `'` or `"` runs to its closing quote, a `"..."`
/// one with its backslash escapes resolved, and cut at the first NUL
/// one makes, as the pin's C strings are. A trailing `;` (after trailing
/// blanks) is not part of the command. The first word is the command's
/// name, without the `.`.
pub struct Args {
    /// The line as written, for the errors that show it.
    line: Vec<u8>,
    words: Vec<String>,
    raw: Vec<Vec<u8>>,
    at: Vec<usize>,
    quoted: Vec<bool>,
}

impl Args {
    pub fn parse(line: &[u8]) -> Args {
        let mut z = line.trim_ascii_end();
        if let Some(s) = z.strip_suffix(b";") {
            z = s.trim_ascii_end();
        }
        let mut a = Args {
            line: line.to_vec(),
            words: Vec::new(),
            raw: Vec::new(),
            at: Vec::new(),
            quoted: Vec::new(),
        };
        let mut h = usize::from(z.first() == Some(&b'.'));
        loop {
            while h < z.len() && z[h].is_ascii_whitespace() {
                h += 1;
            }
            let Some(&delim) = z.get(h) else {
                return a;
            };
            let quoted = delim == b'\'' || delim == b'"';
            h += usize::from(quoted);
            let start = h;
            while h < z.len()
                && if quoted {
                    z[h] != delim
                } else {
                    !z[h].is_ascii_whitespace()
                }
            {
                if quoted && z[h] == b'\\' && delim == b'"' && h + 1 < z.len() {
                    h += 1;
                }
                h += 1;
            }
            let mut word = z[start..h.min(z.len())].to_vec();
            if quoted && delim == b'"' {
                word = resolve_backslashes(&word);
                if let Some(nul) = word.iter().position(|c| *c == 0) {
                    word.truncate(nul);
                }
            }
            h += 1;
            a.words.push(String::from_utf8_lossy(&word).into_owned());
            a.raw.push(word);
            a.at.push(start);
            a.quoted.push(quoted);
        }
    }

    /// The number of words, the command's name included (`nArg`).
    pub fn len(&self) -> usize {
        self.words.len()
    }

    /// Every word as text.
    pub fn words(&self) -> &[String] {
        &self.words
    }

    pub fn get(&self, i: usize) -> Option<&str> {
        self.words.get(i).map(String::as_str)
    }

    /// Word `i` as the bytes it was written with (`"\xff"` is one), empty
    /// past the end.
    pub fn bytes(&self, i: usize) -> &[u8] {
        self.raw.get(i).map_or(b"", Vec::as_slice)
    }

    /// Whether word `i` was written in quotes.
    pub fn quoted(&self, i: usize) -> bool {
        self.quoted.get(i) == Some(&true)
    }

    /// The option word `i` is, without its one or two dashes.
    pub fn option(&self, i: usize) -> Option<&str> {
        option_name(self.get(i)?)
    }

    /// The text of an error in one of the words: the line, a pointer to
    /// the word, and the detail, each after `loc`.
    pub fn error(&self, loc: &str, e: &ArgError) -> String {
        let mut out = Vec::new();
        if let Some(&i) = self.at.get(e.arg) {
            let line = String::from_utf8_lossy(&self.line);
            out.push(format!("{loc} {line}"));
            let width = e.brief.len() + 5;
            out.push(if i > width {
                let pad = 1 + i - width;
                format!("{loc} {:pad$}{} ---^", "", e.brief)
            } else {
                format!("{loc} {:i$}^--- {}", "", e.brief)
            });
        }
        if let Some(d) = &e.detail {
            out.push(format!("{loc} {d}"));
        }
        out.join("\n")
    }
}

/// The pin's `optionMatch`: `-NAME` or `--NAME`, as `NAME`.
pub fn option_name(t: &str) -> Option<&str> {
    let o = t.strip_prefix('-')?;
    Some(o.strip_prefix('-').unwrap_or(o))
}

/// An error in a dot-command's argument: its index, what is wrong (put
/// under the argument) and more about it (`dotCmdError`).
#[derive(Debug, PartialEq, Eq)]
pub struct ArgError {
    pub arg: usize,
    pub brief: String,
    pub detail: Option<String>,
}

impl ArgError {
    pub fn new(arg: usize, brief: &str) -> ArgError {
        ArgError {
            arg,
            brief: brief.to_string(),
            detail: None,
        }
    }

    pub fn with(arg: usize, brief: &str, detail: impl Into<String>) -> ArgError {
        ArgError {
            arg,
            brief: brief.to_string(),
            detail: Some(detail.into()),
        }
    }

    pub fn missing(arg: usize) -> ArgError {
        ArgError::new(arg, "missing argument")
    }
}

/// A dot-command failed.
pub enum Fault {
    /// Its message is printed already.
    Said,
    /// One of its words is wrong.
    Arg(ArgError),
    /// The shell cannot go on: it ends with this status.
    Exit(u8),
}

impl From<ArgError> for Fault {
    fn from(e: ArgError) -> Fault {
        Fault::Arg(e)
    }
}

/// Fail with a message.
pub fn fail<T>(text: impl std::fmt::Display) -> Result<T, Fault> {
    crate::err!("{text}");
    Err(Fault::Said)
}

/// The pin's `should be A, B, or C` (`pickStr`).
pub fn should_be(names: &[&str]) -> String {
    let mut out = "should be".to_string();
    for (i, n) in names.iter().enumerate() {
        out.push_str(match i {
            0 => " ",
            _ if i + 1 == names.len() => ", or ",
            _ => ", ",
        });
        out.push_str(n);
    }
    out
}

/// The pin's `integerValue`: a decimal or `0x` hexadecimal prefix, an
/// optional size suffix (`KiB`, `MB`, ...), 0 for none; the nearest
/// integer for one too large.
pub fn integer_value(arg: &str) -> i64 {
    const SUFFIX: [(&str, u64); 9] = [
        ("KiB", 1024),
        ("MiB", 1024 * 1024),
        ("GiB", 1024 * 1024 * 1024),
        ("KB", 1000),
        ("MB", 1_000_000),
        ("GB", 1_000_000_000),
        ("K", 1000),
        ("M", 1_000_000),
        ("G", 1_000_000_000),
    ];
    const MAX: u64 = i64::MAX.unsigned_abs();
    let neg = arg.starts_with('-');
    let z = arg.strip_prefix(['-', '+']).unwrap_or(arg);
    let (z, radix) = z.strip_prefix("0x").map_or((z, 10), |h| (h, 16));
    let mut v: Option<u64> = Some(0);
    let mut rest = z;
    while let Some(d) = rest.chars().next().and_then(|c| c.to_digit(radix)) {
        // (A decimal number stops at the largest integer; a hexadecimal
        // one takes all 64 bits.)
        v = v
            .and_then(|v| v.checked_mul(u64::from(radix))?.checked_add(u64::from(d)))
            .filter(|v| radix == 16 || *v <= MAX);
        rest = &rest[1..];
    }
    if let Some((_, m)) = SUFFIX.iter().find(|(s, _)| rest.eq_ignore_ascii_case(s)) {
        v = v.and_then(|v| v.checked_mul(*m)).filter(|v| *v <= MAX);
    }
    match v {
        Some(v) if neg && v <= MAX => -(v.cast_signed()),
        Some(v) if !neg => v.cast_signed(),
        _ if neg => i64::MIN,
        _ => i64::MAX,
    }
}

/// The pin's `booleanValue`: digits (or `0x` hex) as a number, `on` /
/// `yes` true, `off` / `no` false; anything else is false with the
/// pin's warning on stderr.
pub fn boolean_value(arg: &str) -> bool {
    let b = arg.as_bytes();
    let digits = if b.starts_with(b"0x") {
        b[2..].iter().all(u8::is_ascii_hexdigit)
    } else {
        !b.is_empty() && b.iter().all(u8::is_ascii_digit)
    };
    if digits {
        return integer_value(arg) & 0xffff_ffff != 0;
    }
    if arg.eq_ignore_ascii_case("on") || arg.eq_ignore_ascii_case("yes") {
        return true;
    }
    if arg.eq_ignore_ascii_case("off") || arg.eq_ignore_ascii_case("no") {
        return false;
    }
    crate::err!("ERROR: Not a boolean value: \"{arg}\". Assuming \"no\".");
    false
}

/// The pin's `resolve_backslashes`, for a `"..."` argument.
pub fn resolve_backslashes(z: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(z.len());
    let mut i = 0;
    while i < z.len() {
        let mut c = z[i];
        if c == b'\\' && i + 1 < z.len() {
            i += 1;
            c = z[i];
            c = match c {
                b'a' => 7,
                b'b' => 8,
                b't' => b'\t',
                b'n' => b'\n',
                b'v' => 11,
                b'f' => 12,
                b'r' => b'\r',
                b'x' => {
                    let mut v = 0u8;
                    let mut n = 0;
                    while n < 2 {
                        let Some(d) = z.get(i + 1).and_then(|c| (*c as char).to_digit(16)) else {
                            break;
                        };
                        v = (v << 4) | d as u8;
                        i += 1;
                        n += 1;
                    }
                    v
                }
                b'0'..=b'7' => {
                    let mut v = c - b'0';
                    for _ in 0..2 {
                        match z.get(i + 1) {
                            Some(d @ b'0'..=b'7') => {
                                v = (v << 3).wrapping_add(d - b'0');
                                i += 1;
                            }
                            _ => break,
                        }
                    }
                    v
                }
                c => c,
            };
        }
        out.push(c);
        i += 1;
    }
    out
}
