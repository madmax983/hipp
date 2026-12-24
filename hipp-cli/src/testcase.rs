//! `.testcase` and `.check`: what the shell prints, kept and compared
//! with what a script expects (`dotCmdTestcase`, `dotCmdCheck` and
//! `testcase_glob` of SQLite 3.54.1's `shell.c`; v0.17, #65).

use crate::args::{ArgError, Args, Fault, option_name};
use crate::output::error_prefix;
use crate::shell::Shell;
use crate::term;

/// The most bytes of a test case's name that are kept.
const NAME_MAX: usize = 29;

/// The session's test cases.
#[derive(Debug, Default)]
pub struct Tests {
    /// The active `.testcase`, empty for none.
    name: String,
    run: usize,
    pub errors: usize,
}

impl Tests {
    /// What the shell says of them as it ends, if any ran.
    pub fn summary(&self) -> Option<String> {
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        (self.run > 0).then(|| {
            format!(
                "{} test{} run with {} error{}\n",
                self.run,
                plural(self.run),
                self.errors,
                plural(self.errors)
            )
        })
    }
}

/// How `.check` compares.
#[derive(Clone, Copy, PartialEq, Eq)]
enum How {
    Glob,
    NotGlob,
    Exact,
}

impl Shell {
    fn input_name(&self) -> &str {
        match (&self.source, &self.prefix) {
            (Some(f), _) => f,
            (None, Some(p)) if p.starts_with("argv[") => "<cmdline>",
            _ => "<stdin>",
        }
    }

    /// `.testcase ?NAME?`: start keeping the output.
    pub fn testcase(&mut self, args: &Args) -> Result<(), Fault> {
        let mut name: Option<&str> = None;
        let mut i = 1;
        while let Some(z) = args.get(i) {
            if option_name(z) == Some("error-prefix") {
                self.prefix = Some(error_prefix(args, i)?).filter(|p| !p.is_empty());
                i += 1;
            } else if name.is_some() {
                return Err(ArgError::new(i, "unknown option").into());
            } else {
                name = Some(z);
            }
            i += 1;
        }
        let mut name = match name {
            Some(n) => n.to_string(),
            None => format!("{}:{}", self.input_name(), self.line),
        };
        name.truncate(name.floor_char_boundary(NAME_MAX));
        self.io.out.reset(&mut self.io.modes);
        term::capture_start();
        self.tests.name = name;
        Ok(())
    }

    /// `.check ?OPTIONS? PATTERN`: compare what was kept.
    pub fn check(&mut self, args: &Args) -> Result<(), Fault> {
        let start = self.line;
        if self.tests.name.is_empty() {
            return Err(ArgError::new(0, "no .testcase is active").into());
        }
        let mut keep = false;
        let mut how: Option<How> = None;
        let mut pattern: Option<usize> = None;
        for (i, z) in args.words().iter().enumerate().skip(1) {
            let asked = match option_name(z) {
                Some("keep") => {
                    keep = true;
                    continue;
                }
                Some("show") => {
                    if let Some(text) = term::captured() {
                        self.io.out.uncaptured(&text);
                    }
                    keep = true;
                    continue;
                }
                Some("glob") => How::Glob,
                Some("notglob") => How::NotGlob,
                Some("exact") => How::Exact,
                _ if pattern.is_some() => {
                    return Err(ArgError::new(i, "unknown option").into());
                }
                _ => {
                    pattern = Some(i);
                    continue;
                }
            };
            if how.is_some_and(|h| h != asked) {
                return Err(ArgError::new(i, "incompatible with prior options").into());
            }
            how = Some(asked);
        }
        let Some(pattern) = pattern else {
            return Err(ArgError::new(0, "no PATTERN specified").into());
        };
        let got = term::captured().unwrap_or_default();
        let mark = args.get(pattern).and_then(|p| p.strip_prefix("<<"));
        let want = match mark.filter(|m| !m.is_empty()) {
            Some(mark) => self.here_text(mark).0,
            None => args.bytes(pattern).to_vec(),
        };
        let globbed = || glob(&[b"*", want.as_slice(), b"*"].concat(), &got);
        let ok = match how {
            Some(How::Glob) => globbed(),
            Some(How::NotGlob) => !globbed(),
            Some(How::Exact) => got == want,
            None => lines(&got) == lines(&want),
        };
        self.tests.run += 1;
        if !ok {
            self.tests.errors += 1;
            // (To standard error itself, never into the capture.)
            let show = String::from_utf8_lossy;
            eprintln!(
                "{}:{start}: .check failed for testcase {}\nExpected: [{}]\nGot:      [{}]",
                self.input_name(),
                self.tests.name,
                show(&want),
                show(&got)
            );
        }
        if !keep {
            self.io.out.reset(&mut self.io.modes);
            self.tests.name.clear();
        }
        Ok(())
    }
}

/// `b` without the line ends around it.
fn lines(b: &[u8]) -> &[u8] {
    let end = |c: &u8| matches!(c, b'\n' | b'\r');
    let from = b.iter().position(|c| !end(c)).unwrap_or(b.len());
    let to = b.iter().rposition(|c| !end(c)).map_or(from, |i| i + 1);
    &b[from..to]
}

fn space(b: &[u8], i: usize) -> bool {
    b.get(i)
        .is_some_and(|c| c.is_ascii_whitespace() || *c == 0x0b)
}

/// The pin's glob for test results: `*`, `?` and `[...]`, a blank for
/// any run of them, and `#` for an integer.
fn glob(p: &[u8], z: &[u8]) -> bool {
    let (mut p, mut z) = (p, z);
    while let Some((&c, rest)) = p.split_first() {
        p = rest;
        match c {
            _ if space(&[c], 0) => {
                if !space(z, 0) {
                    return false;
                }
                p = p.trim_ascii_start();
                z = z.trim_ascii_start();
            }
            b'*' => {
                while let Some((&c @ (b'*' | b'?'), rest)) = p.split_first() {
                    p = rest;
                    if c == b'?' {
                        let Some((_, rest)) = z.split_first() else {
                            return false;
                        };
                        z = rest;
                    }
                }
                let Some(&c) = p.first() else {
                    return true;
                };
                // (The byte after a `*` stands for itself, unless it
                // starts a set.)
                return (0..z.len()).any(|i| {
                    if c == b'[' {
                        glob(p, &z[i..])
                    } else {
                        z[i] == c && glob(&p[1..], &z[i + 1..])
                    }
                });
            }
            b'?' => {
                let Some((_, rest)) = z.split_first() else {
                    return false;
                };
                z = rest;
            }
            b'[' => {
                let Some((&c, rest)) = z.split_first() else {
                    return false;
                };
                z = rest;
                let Some((within, rest)) = set(p, c) else {
                    return false;
                };
                if !within {
                    return false;
                }
                p = rest;
            }
            b'#' => {
                let sign = usize::from(matches!(z.first(), Some(b'-' | b'+')));
                let digits = z[sign..].iter().take_while(|c| c.is_ascii_digit()).count();
                if digits == 0 {
                    return false;
                }
                z = &z[sign + digits..];
            }
            c => {
                let Some((&d, rest)) = z.split_first() else {
                    return false;
                };
                if c != d {
                    return false;
                }
                z = rest;
            }
        }
    }
    z.trim_ascii_start().is_empty()
}

/// Whether the `[...]` set that `p` is the rest of holds `c`, and what
/// follows it; `None` for a set without an end.
fn set(p: &[u8], c: u8) -> Option<(bool, &[u8])> {
    let mut rest = p;
    let mut next = || {
        let (&d, r) = rest.split_first()?;
        rest = r;
        Some((d, r.first().copied()))
    };
    let mut seen = false;
    let mut prior = 0;
    let (mut d, mut ahead) = next()?;
    let invert = d == b'^';
    if invert {
        (d, ahead) = next()?;
    }
    if d == b']' {
        seen = c == b']';
        (d, ahead) = next()?;
    }
    while d != b']' {
        if d == b'-' && prior > 0 && ahead.is_some_and(|e| e != b']') {
            let (to, _) = next()?;
            seen |= (prior..=to).contains(&c);
            prior = 0;
        } else {
            seen |= c == d;
            prior = d;
        }
        (d, ahead) = next()?;
    }
    Some((seen != invert, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        let yes = [
            ("a b", "a \n\t b"),
            ("*x#y*", "..x-12y.."),
            ("a[b-d]e", "ace"),
            ("a[^b-d]e", "aze"),
            ("[]]", "]"),
            ("a*c", "abcbc\n"),
            ("?b", "ab"),
            ("*[0-9]", "ab3"),
            ("[a-]", "-"),
        ];
        for (p, z) in yes {
            assert!(glob(p.as_bytes(), z.as_bytes()), "{p} {z}");
        }
        let no = [
            ("a b", "ab"),
            ("#", "x"),
            ("a[b-d]e", "aze"),
            ("a?", "a"),
            ("[ab", "a"),
            ("a*c", "abd"),
        ];
        for (p, z) in no {
            assert!(!glob(p.as_bytes(), z.as_bytes()), "{p} {z}");
        }
    }
}
