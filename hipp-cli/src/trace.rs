//! `.trace`: each statement printed as it runs (`sql_trace_callback` of
//! SQLite 3.54.1's `shell.c`; v0.17, #65). hipp traces the statements
//! typed or read, not those its own dot-commands or triggers run.

use std::io::Write;

use crate::args::{Args, Fault, fail, option_name};
use crate::err;

/// Where the trace goes.
enum To {
    Stdout,
    Stderr,
    File(std::fs::File),
}

/// `.trace`'s settings.
#[derive(Default)]
pub struct Trace {
    to: Option<To>,
    /// `--expanded`: with the parameters' values in their places.
    expanded: bool,
    stmt: bool,
    row: bool,
    profile: bool,
    close: bool,
}

impl Trace {
    pub fn command(&mut self, args: &Args) -> Result<(), Fault> {
        (self.stmt, self.row, self.profile, self.close) = (false, false, false, false);
        for z in &args.words()[1..] {
            match option_name(z) {
                Some("expanded") => self.expanded = true,
                Some("plain") => self.expanded = false,
                Some("profile") => self.profile = true,
                Some("row") => self.row = true,
                Some("stmt") => self.stmt = true,
                Some("close") => self.close = true,
                Some(_) => {
                    return fail(format_args!("Unknown option \"{z}\" on \".trace\""));
                }
                None => {
                    self.to = match z.as_str() {
                        "off" => None,
                        "stdout" => Some(To::Stdout),
                        "stderr" => Some(To::Stderr),
                        file => match std::fs::File::create(file) {
                            Ok(f) => Some(To::File(f)),
                            Err(_) => {
                                err!("Error: cannot open \"{file}\"");
                                None
                            }
                        },
                    };
                }
            }
        }
        if !(self.stmt || self.row || self.profile || self.close) {
            self.stmt = true;
        }
        Ok(())
    }

    pub fn on(&self) -> bool {
        self.to.is_some() && (self.stmt || self.row || self.profile)
    }

    fn print(&mut self, out: &mut crate::output::Output, line: &str) {
        match &mut self.to {
            Some(To::Stdout) => out.console(line),
            Some(To::Stderr) => err!("{}", line.trim_end_matches('\n')),
            Some(To::File(f)) => {
                let _ = f.write_all(line.as_bytes());
            }
            None => {}
        }
    }

    /// A statement starts, or gives a row.
    pub fn step(&mut self, out: &mut crate::output::Output, sql: &str, row: bool) {
        if if row { self.row } else { self.stmt } {
            self.print(out, &format!("{};\n", sql.trim_end_matches(';')));
        }
    }

    /// A statement is done.
    pub fn done(&mut self, out: &mut crate::output::Output, sql: &str, took: std::time::Duration) {
        if self.profile {
            let sql = sql.trim_end_matches(';');
            self.print(out, &format!("{sql}; -- {} ns\n", took.as_nanos()));
        }
    }

    /// The database is closed, and the trace of it over.
    pub fn closed(&mut self, out: &mut crate::output::Output) {
        if self.close {
            self.print(out, "-- closing database connection\n");
        }
        (self.stmt, self.row, self.profile, self.close) = (false, false, false, false);
    }

    /// `sql` as the trace shows it: with `value(i)`, the text of
    /// parameter `i`, in its place if it is `--expanded`.
    pub fn text(
        &self,
        sql: &str,
        number: &dyn Fn(&str) -> usize,
        value: &dyn Fn(usize) -> String,
    ) -> String {
        if self.expanded {
            expand(sql, number, value)
        } else {
            sql.to_string()
        }
    }
}

/// Put the parameters' values in their places (`sqlite3_expanded_sql`).
/// `number` finds a named parameter's index.
fn expand(sql: &str, number: &dyn Fn(&str) -> usize, value: &dyn Fn(usize) -> String) -> String {
    let b = sql.as_bytes();
    let name = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$') || c >= 0x80;
    let to = |from: usize, end: &str| {
        sql[from..]
            .find(end)
            .map_or(b.len(), |i| from + i + end.len())
    };
    let mut out = String::new();
    // The highest parameter number so far: a bare `?` is the next.
    let mut last = 0;
    let mut i = 0;
    while let Some(&c) = b.get(i) {
        let next = b.get(i + 1).copied().unwrap_or(0);
        let end = match c {
            b'\'' | b'"' | b'`' => to(i + 1, &char::from(c).to_string()),
            b'[' => to(i, "]"),
            b'-' if next == b'-' => to(i, "\n"),
            b'/' if next == b'*' => to(i + 2, "*/"),
            b'?' => i + 1 + b[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count(),
            b':' | b'@' | b'$' if name(next) => {
                i + 1 + b[i + 1..].iter().take_while(|c| name(**c)).count()
            }
            c if name(c) => i + b[i..].iter().take_while(|c| name(**c)).count(),
            _ => i + sql[i..].chars().next().map_or(1, char::len_utf8),
        };
        let word = &sql[i..end];
        i = end;
        let n = match c {
            b'?' if word.len() == 1 => last + 1,
            b'?' => word[1..].parse().unwrap_or(0),
            b':' | b'@' | b'$' if word.len() > 1 => number(word),
            _ => {
                out.push_str(word);
                continue;
            }
        };
        last = last.max(n);
        out.push_str(&value(n));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_take_their_values() {
        let number = |n: &str| if n == ":a" { 2 } else { 3 };
        let value = |i: usize| format!("<{i}>");
        let text = expand(
            "SELECT ?, ':a', :a, $b -- ?\n, \"?\", ?7, ?, é",
            &number,
            &value,
        );
        assert_eq!(
            text,
            "SELECT <1>, ':a', <2>, <3> -- ?\n, \"?\", <7>, <8>, é"
        );
    }
}
