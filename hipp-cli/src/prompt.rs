//! The prompts of an interactive session and `.prompt`, which sets them
//! (`expand_prompt` of SQLite 3.54.1's `shell.c`; v0.17, #65).

use hipp::Storage;

use crate::args::{ArgError, Args, option_name};
use crate::output::Output;
use crate::render::width_bare;
use crate::shell::Shell;

/// The main and the continuation prompt.
#[derive(Debug, Default)]
pub struct Prompts {
    set: [Option<String>; 2],
    /// `--color` or `--no-color`; else as `NO_COLOR` says.
    color: Option<bool>,
    /// `--hard-reset`: `SQLITE_PS1` and `SQLITE_PS2` no longer count.
    own: bool,
}

impl Prompts {
    /// The prompt before it is expanded.
    fn text(&self, more: bool) -> String {
        let i = usize::from(more);
        let color = self
            .color
            .unwrap_or_else(|| std::env::var_os("NO_COLOR").is_none());
        let env = || {
            (!self.own)
                .then(|| std::env::var(["SQLITE_PS1", "SQLITE_PS2"][i]).ok())
                .flatten()
        };
        self.set[i].clone().or_else(env).unwrap_or_else(|| {
            match (more, color) {
                (false, false) => "/A-/v /f-> ",
                (false, true) => "/e[1;32m/A-/v /e[1;/x33/:36/;m/m/e[3m/;/f/;/e[0m-> ",
                (true, false) => "/B/C-> ",
                (true, true) => "/B/e[1;/x33/:36/;m/C/e[0m-> ",
            }
            .to_string()
        })
    }

    /// `.prompt ?OPTIONS? ?MAIN? ?CONTINUATION?`
    pub fn command(&mut self, args: &Args, out: &mut Output) -> Result<(), ArgError> {
        let mut count = 0;
        let mut options = true;
        let mut unquoted = None;
        for (i, z) in args.words().iter().enumerate().skip(1) {
            if options && let Some(o) = option_name(z) {
                match o {
                    "reset" => self.set = [None, None],
                    "hard-reset" => {
                        self.own = true;
                        self.set = [None, None];
                    }
                    "show" => {
                        out.console(&format!(
                            "Main prompt:  '{}'\nContinuation: '{}'\n",
                            self.text(false),
                            self.text(true)
                        ));
                    }
                    "color" => self.color = Some(true),
                    "no-color" => self.color = Some(false),
                    "" => options = false,
                    _ => return Err(ArgError::new(i, "unknown option")),
                }
            } else if count > 1 {
                return Err(ArgError::new(i, "extra argument"));
            } else if !args.quoted(i) && z.bytes().all(|c| c.is_ascii_lowercase()) {
                unquoted = Some(ArgError::new(i, "use quotes around the prompt string"));
            } else {
                self.set[count] = Some(z.clone());
                count += 1;
            }
        }
        unquoted.map_or(Ok(()), Err)
    }
}

/// What a prompt's `/` codes stand for.
struct Facts<'a> {
    in_transaction: bool,
    read_only: bool,
    /// The database's file, `None` for one in memory.
    file: Option<&'a str>,
    /// The statement typed so far.
    typed: &'a [u8],
}

/// Expand a prompt, and give where its `/B` is.
fn expand(prompt: &str, facts: &Facts<'_>) -> (Vec<u8>, Option<usize>) {
    let b = prompt.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut fill = None;
    let mut date: Option<usize> = None;
    // A bit for each open condition, the innermost lowest: set while its
    // text is left out.
    let mut off = 0u32;
    let mut i = 0;
    while let Some(&c) = b.get(i) {
        i += 1;
        if c != b'/' {
            if off == 0 {
                out.push(c);
            }
            continue;
        }
        let Some(&c) = b.get(i) else { break };
        i += 1;
        let mut put = |text: &[u8]| {
            if off == 0 {
                out.extend_from_slice(text);
            }
        };
        match c {
            b'/' => put(b"/"),
            b'0'..=b'7' => {
                let mut v = u32::from(c - b'0');
                let end = i + 2;
                while i < end
                    && let Some(d @ b'0'..=b'7') = b.get(i)
                {
                    v = v * 8 + u32::from(d - b'0');
                    i += 1;
                }
                put(&[v as u8]);
            }
            b'e' => put(b"\x1b"),
            b'A' => put(b"hipp"),
            b'V' => put(env!("CARGO_PKG_VERSION").as_bytes()),
            b'v' => {
                let version = env!("CARGO_PKG_VERSION");
                put(version.rsplit_once('.').map_or(version, |v| v.0).as_bytes());
            }
            b':' => off ^= 1,
            b';' => off >>= 1,
            b'x' => off = off << 1 | u32::from(!facts.in_transaction),
            b'r' => off = off << 1 | u32::from(!facts.read_only),
            b'm' => off = off << 1 | u32::from(facts.file.is_some()),
            b'f' => {
                let f = facts.file.unwrap_or("memory");
                let tail = f.rsplit_once('/').map_or(f, |f| f.1);
                put(if tail.is_empty() { f } else { tail }.as_bytes());
            }
            b'F' => put(facts.file.unwrap_or("memory").as_bytes()),
            b'~' => {
                let f = facts.file.unwrap_or("memory");
                let home = std::env::var("HOME").unwrap_or_default();
                match f.strip_prefix(&home).filter(|f| !f.is_empty()) {
                    Some(rest) => put(format!("~{rest}").as_bytes()),
                    None => put(f.as_bytes()),
                }
            }
            b'h' | b'H' => {
                let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
                    .or_else(|_| std::env::var("HOSTNAME"))
                    .unwrap_or_else(|_| "?".to_string());
                let host = host.trim();
                let short = host.split('.').next().unwrap_or(host);
                put(if c == b'h' { short } else { host }.as_bytes());
            }
            b'u' => {
                let user = ["USER", "LOGNAME"]
                    .iter()
                    .filter_map(|n| std::env::var(n).ok())
                    .find(|u| !u.is_empty());
                put(user.as_deref().unwrap_or("?").as_bytes());
            }
            b'C' => put(&crate::scan::completion(facts.typed)),
            b'B' => {
                if off == 0 {
                    fill = Some(out.len());
                }
            }
            b'D' => match date.take() {
                None => date = Some(out.len()),
                Some(from) if off == 0 => {
                    let format = out.split_off(from);
                    out.extend_from_slice(&now(&format));
                }
                Some(_) => {}
            },
            c => {
                out.extend_from_slice(b"UNKNOWN(\"/");
                out.push(c);
                out.extend_from_slice(b"\")");
            }
        }
    }
    (out, fill)
}

/// The local time in a `strftime` format.
fn now(format: &[u8]) -> Vec<u8> {
    let format = crate::render::Val::Text(format.to_vec());
    crate::db::from_image(Vec::new())
        .ok()
        .and_then(|mut db| {
            let row = db.rows("SELECT strftime(?1,'now','localtime')", &[format]);
            Some(row.ok()?.first()?.first()?.text())
        })
        .unwrap_or_default()
}

impl Shell {
    /// The prompt for the next line, after the lines `typed`.
    pub fn prompt(&mut self, typed: &[u8]) -> Vec<u8> {
        let more = !typed.is_empty();
        let main = self.prompts.text(false);
        let text = self.prompts.text(more);
        let (in_transaction, read_only) = self
            .opened()
            .map_or((false, false), |d| (d.in_transaction(), d.is_read_only()));
        // (The file's full name once it is open.)
        let file = self
            .opened()
            .map(|d| String::from_utf8_lossy(d.conn.storage().file_name()).into_owned())
            .filter(|f| !f.is_empty())
            .or_else(|| self.path().map(str::to_string))
            .filter(|p| !matches!(p.as_str(), "" | ":memory:"));
        let facts = |typed| Facts {
            in_transaction,
            read_only,
            file: file.as_deref(),
            typed,
        };
        let (mut out, fill) = expand(&text, &facts(typed));
        if more && let Some(at) = fill {
            let wide = width_bare(&expand(&main, &facts(b"")).0);
            let blanks = wide.saturating_sub(width_bare(&out));
            out.splice(at..at, std::iter::repeat_n(b' ', blanks));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(prompt: &str, facts: &Facts<'_>) -> String {
        String::from_utf8_lossy(&expand(prompt, facts).0).into_owned()
    }

    #[test]
    fn codes() {
        let memory = Facts {
            in_transaction: false,
            read_only: false,
            file: None,
            typed: b"SELECT (1, 'a",
        };
        let file = Facts {
            in_transaction: true,
            file: Some("/tmp/x/a.db"),
            typed: b"",
            ..memory
        };
        assert_eq!(shown("a//b/101/e", &memory), "a/bA\x1b");
        assert_eq!(shown("/f /F/", &memory), "memory memory");
        assert_eq!(shown("/f /F", &file), "a.db /tmp/x/a.db");
        assert_eq!(shown("/xin/:out/;.", &memory), "out.");
        assert_eq!(shown("/xin/:out/;.", &file), "in.");
        assert_eq!(shown("/m/xa/;/;b", &file), "b");
        assert_eq!(shown("/C", &memory), "');");
        assert_eq!(shown("/q", &memory), "UNKNOWN(\"/q\")");
    }
}
