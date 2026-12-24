//! Where the shell's output goes: `.output`, `.once`, `.excel` and
//! `.www` (`dotCmdOutput`, `output_redir` and `output_reset` of SQLite
//! 3.54.1's `shell.c`).

use std::hash::{BuildHasher, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::args::{ArgError, Args, Fault, fail, option_name};
use crate::mode::Modes;
use crate::term;

/// How long a file opened with `xdg-open` is kept for its reader.
const TEMP_LIFE: Duration = Duration::from_secs(10);

const BOM: &[u8] = b"\xef\xbb\xbf";

/// What a write goes to.
enum Sink {
    /// Standard output, or what captures it (`.testcase`).
    Stdout(std::io::BufWriter<std::io::Stdout>),
    Stderr,
    File(std::io::BufWriter<std::fs::File>),
    Pipe(Child),
}

/// The shell's output (`ShellState.out` and what goes with it).
pub struct Output {
    sink: Sink,
    /// The file or command, as `.show` names it; empty for the start's
    /// standard output.
    name: String,
    /// A `.once` output ends after this many more dot-commands, or
    /// after the next SQL (`nPopOutput`).
    pop: u8,
    /// The temporary file `.excel` or `.www` opens at the output's end.
    open: Option<PathBuf>,
    /// Temporary files being read, and when each may go.
    temps: Vec<(PathBuf, Instant)>,
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match &mut self.sink {
            Sink::Stdout(w) => {
                if term::capture(buf) {
                    Ok(buf.len())
                } else {
                    w.write(buf)
                }
            }
            Sink::Stderr => std::io::stderr().write(buf),
            Sink::File(w) => w.write(buf),
            Sink::Pipe(c) => match c.stdin.as_mut() {
                Some(s) => s.write(buf),
                None => Ok(buf.len()),
            },
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match &mut self.sink {
            Sink::Stdout(w) => w.flush(),
            Sink::Stderr => Ok(()),
            Sink::File(w) => w.flush(),
            Sink::Pipe(c) => c.stdin.as_mut().map_or(Ok(()), Write::flush),
        }
    }
}

/// `.output`'s options that write a temporary file for another program.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Viewer {
    Spreadsheet,
    Editor,
    Browser,
}

impl Output {
    pub fn new() -> Output {
        Output {
            sink: Sink::Stdout(std::io::BufWriter::new(std::io::stdout())),
            name: String::new(),
            pop: 0,
            open: None,
            temps: Vec::new(),
        }
    }

    /// `.show`'s `output:`.
    pub fn name(&self) -> &str {
        if self.name.is_empty() {
            "stdout"
        } else {
            &self.name
        }
    }

    /// Print to standard output wherever the output goes (into the
    /// capture, if there is one).
    pub fn console(&mut self, text: &str) {
        if !term::capture(text.as_bytes()) {
            self.uncaptured(text.as_bytes());
        }
    }

    /// Print to standard output past any capture.
    pub fn uncaptured(&mut self, text: &[u8]) {
        if let Sink::Stdout(w) = &mut self.sink {
            let _ = w.write_all(text);
        } else {
            let mut out = std::io::stdout();
            let _ = out.write_all(text);
            let _ = out.flush();
        }
    }

    /// An echoed input line: to the output, never into the capture.
    pub fn echo(&mut self, text: &[u8]) {
        if matches!(self.sink, Sink::Stdout(_)) {
            self.uncaptured(text);
            self.uncaptured(b"\n");
        } else {
            let _ = self.write_all(text);
            let _ = self.write_all(b"\n");
        }
        let _ = self.flush();
    }

    fn redirect(&mut self, to: Sink, modes: &Modes) {
        self.sink = to;
        if modes.now.is("www") {
            let _ = self.write_all(b"<!DOCTYPE html>\n<HTML><BODY><PRE>\n");
        }
    }

    /// Back to standard output, any capture dropped.
    pub fn reset(&mut self, modes: &mut Modes) {
        let pipe = matches!(self.sink, Sink::Pipe(_));
        if !pipe && modes.now.is("www") {
            let _ = self.write_all(b"</PRE></BODY></HTML>\n");
        }
        let _ = self.flush();
        if !matches!(self.sink, Sink::Stdout(_)) {
            let old = std::mem::replace(&mut self.sink, Output::new().sink);
            if let Sink::Pipe(mut c) = old {
                drop(c.stdin.take());
                let _ = c.wait();
            }
        }
        if !pipe && let Some(file) = self.open.take() {
            self.view(file);
            modes.pop();
        }
        self.name.clear();
        term::capture_end();
    }

    /// Open a finished temporary file in the program for its type.
    fn view(&mut self, file: PathBuf) {
        let cmd = format!("xdg-open {} 2>/dev/null", file.display());
        if system(&cmd) == 0 {
            self.temps.push((file, Instant::now() + TEMP_LIFE));
        } else {
            crate::err!("Failed: [{cmd}]");
            let _ = std::fs::remove_file(file);
        }
    }

    /// Remove the temporary files whose time is over; with `all`, wait
    /// for the others.
    pub fn clear_temps(&mut self, all: bool) {
        let Some(last) = self.temps.iter().map(|t| t.1).max() else {
            return;
        };
        let left = last.saturating_duration_since(Instant::now());
        if all && !left.is_zero() {
            if left >= Duration::from_secs(1) {
                let line = format!(
                    "Waiting about {}.{} seconds to delete temp file(s)\n",
                    left.as_secs(),
                    left.subsec_millis() / 100
                );
                let _ = self.write_all(line.as_bytes());
                let _ = self.flush();
            }
            std::thread::sleep(left);
        }
        let now = Instant::now();
        self.temps
            .retain(|(f, at)| *at > now || std::fs::remove_file(f).is_err() && f.exists());
    }

    /// The end of a dot-command: a `.once` output lasts one more.
    pub fn command_done(&mut self, modes: &mut Modes) {
        if self.pop > 0 {
            self.pop -= 1;
            if self.pop == 0 {
                self.reset(modes);
            }
        }
    }

    /// The end of the SQL: a `.once` output ends.
    pub fn sql_done(&mut self, modes: &mut Modes) {
        if self.pop > 0 {
            self.pop = 0;
            self.reset(modes);
        } else {
            self.clear_temps(false);
        }
    }

    /// `.output`, `.once`, `.excel` and `.www`. `prefix` is the
    /// `--error-prefix` in effect.
    pub fn command(
        &mut self,
        args: &Args,
        modes: &mut Modes,
        prefix: &mut Option<String>,
    ) -> Result<(), Fault> {
        let name = args.get(0).unwrap_or("");
        let mut viewer = match name.as_bytes().first() {
            Some(b'e') => Some(Viewer::Spreadsheet),
            Some(b'w') => Some(Viewer::Browser),
            _ => None,
        };
        let once = viewer.is_some() || name.len() >= 2 && "once".starts_with(name);
        let own_name = viewer.is_some();
        let (mut bom, mut plain, mut keep) = (false, false, false);
        let mut file: Option<String> = None;
        let mut i = 0;
        while let Some(z) = {
            i += 1;
            args.get(i)
        } {
            let incompatible = || Fault::from(ArgError::new(i, "incompatible with prior options"));
            if let Some(o) = option_name(z) {
                match o {
                    "bom" => bom = true,
                    "plain" => plain = true,
                    "e" | "w" | "x" if !own_name => {
                        if keep || viewer.is_some() {
                            return Err(incompatible());
                        }
                        viewer = Some(match o {
                            "e" => Viewer::Editor,
                            "w" => Viewer::Browser,
                            _ => Viewer::Spreadsheet,
                        });
                    }
                    "show" => {
                        if let Some(text) = term::captured() {
                            self.uncaptured(&text);
                        }
                    }
                    "keep" => keep = true,
                    "error-prefix" => {
                        *prefix = Some(error_prefix(args, i)?).filter(|p| !p.is_empty());
                        i += 1;
                    }
                    _ => return Err(ArgError::new(i, "unknown option").into()),
                }
            } else if file.is_none() && viewer.is_none() {
                if keep {
                    return Err(incompatible());
                }
                if z == "memory" && once {
                    return Err(ArgError::new(0, "cannot redirect to \"memory\"").into());
                }
                if z.starts_with('|') {
                    file = Some(args.words()[i..].join(" "));
                    break;
                }
                file = Some(if z == "off" { "/dev/null" } else { z }.to_string());
            } else {
                return Err(ArgError::new(i, "surplus argument").into());
            }
        }
        self.pop = if once { 2 } else { 0 };
        if !keep {
            self.reset(modes);
        }
        if let Some(v) = viewer {
            let temp = temp_file(match v {
                Viewer::Spreadsheet => "csv",
                Viewer::Browser => "html",
                Viewer::Editor => "txt",
            });
            modes.push();
            match v {
                Viewer::Spreadsheet => {
                    let m = &mut modes.now;
                    m.echo = false;
                    m.layout("csv");
                    m.spec.colsep = Some(b",".to_vec());
                    m.spec.rowsep = Some(b"\r\n".to_vec());
                }
                Viewer::Browser if !plain => modes.now.layout("www"),
                _ => {}
            }
            file = Some(temp.display().to_string());
            self.open = Some(temp);
        }
        if keep {
            return Ok(());
        }
        let file = file.unwrap_or_else(|| "stdout".to_string());
        if file == "memory" {
            term::capture_start();
            return Ok(());
        }
        if let Some(cmd) = file.strip_prefix('|') {
            let child = Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .stdin(Stdio::piped())
                .spawn();
            let Ok(child) = child else {
                return fail(format_args!("Error: cannot open pipe \"{cmd}\""));
            };
            self.redirect(Sink::Pipe(child), modes);
        } else {
            let to = match file.as_str() {
                "stdout" => Output::new().sink,
                "stderr" => Sink::Stderr,
                _ => match std::fs::File::create(&file) {
                    Ok(f) => Sink::File(std::io::BufWriter::new(f)),
                    Err(_) => {
                        return fail(format_args!(
                            "Error: cannot open \"{file}\"\nError: cannot write to \"{file}\""
                        ));
                    }
                },
            };
            self.redirect(to, modes);
        }
        if bom {
            let _ = self.write_all(BOM);
        }
        if plain && viewer == Some(Viewer::Browser) {
            let _ = self.write_all(b"<!DOCTYPE html>\n<BODY>\n<PLAINTEXT>\n");
        }
        self.name = file;
        Ok(())
    }
}

/// The value of an `--error-prefix` at word `i`.
pub fn error_prefix(args: &Args, i: usize) -> Result<String, ArgError> {
    args.get(i + 1)
        .map(str::to_string)
        .ok_or_else(|| ArgError::missing(i))
}

/// Run a command line, as C's `system`: its wait status.
pub fn system(cmd: &str) -> i32 {
    match Command::new("sh").arg("-c").arg(cmd).status() {
        #[cfg(unix)]
        Ok(s) => std::os::unix::process::ExitStatusExt::into_raw(s),
        #[cfg(not(unix))]
        Ok(s) => s.code().unwrap_or(1),
        Err(_) => 1,
    }
}

/// The user's home directory.
pub fn home() -> Option<PathBuf> {
    std::env::home_dir().filter(|h| !h.as_os_str().is_empty())
}

/// The name of a new temporary file in the home directory.
fn temp_file(suffix: &str) -> PathBuf {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut r = 0;
    let name: String = (0..31)
        .map(|i| {
            if i % 12 == 0 {
                // (Each `RandomState` hashes with keys of its own.)
                r = std::collections::hash_map::RandomState::new()
                    .build_hasher()
                    .finish();
            }
            let c = DIGITS[usize::try_from(r % 36).unwrap_or(0)];
            r /= 36;
            char::from(c)
        })
        .collect();
    home()
        .unwrap_or_else(|| Path::new(".").to_path_buf())
        .join(format!("temp-{name}.{suffix}"))
}
