//! The shell's session: its input loop, the SQL it runs and its
//! dot-commands (`process_input`, `runOneSqlLine` and `do_meta_command`
//! of SQLite 3.54.1's `shell.c`; v0.17). A dot-command is found by its
//! name or a prefix of it (`.h` is `.headers`) and fails with the pin's
//! messages (`Usage: ...`, or the line with a pointer to the word that
//! is wrong). The larger commands have modules of their own:
//! [`mode`](crate::mode), [`output`](crate::output),
//! [`files`](crate::files), [`import`](crate::import),
//! [`testcase`](crate::testcase), [`trace`](crate::trace) and
//! [`prompt`](crate::prompt).

use std::io::{BufRead, Write};

use hipp::storage::block_on;

use crate::args::{ArgError, Args, Fault, boolean_value, fail, integer_value};
use crate::db::Db;
use crate::files::Opening;
use crate::mode::Modes;
use crate::output::Output;
use crate::prompt::Prompts;
use crate::render::{MAX_WIDTH, Switch};
use crate::scan::{Scan, complete};
use crate::testcase::Tests;
use crate::trace::Trace;
use crate::{Params, err};

/// The deepest `.read` inside `.read` (`MAX_INPUT_NESTING`).
const MAX_NESTING: usize = 25;

/// The connections `.connection` switches between.
const CONNECTIONS: usize = 5;

/// `.timer`: off, on, or on for the next SQL only.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Timer {
    Off,
    On,
    Once,
}

/// Everything of the session but its database.
pub struct Io {
    pub modes: Modes,
    pub out: Output,
    pub changes: bool,
    pub timer: Timer,
    /// The seconds the last timed SQL took: the `$TIMER` parameter.
    pub last_time: f64,
    pub params: Params,
    pub trace: Trace,
}

/// Where an SQL statement came from, as the pin names it in an SQL
/// error (`runOneSqlLine`): `Parse error in 2nd command line argument:`,
/// `Error near line 3:` (standard input), `... near line 3 of
/// FILE:` (a `.read` file, also under a command-line argument).
#[derive(Clone, Debug)]
pub enum SqlAt {
    /// The N-th command-line argument (one-shot SQL or `-cmd`).
    Arg(usize),
    /// The chunk starting on line N of standard input (`None`) or of a
    /// `.read` source.
    Line(Option<String>, usize),
}

impl SqlAt {
    /// The pin's prefix for an error of `kind` (`Parse error`,
    /// `Runtime error`, `Error`).
    fn prefix(&self, kind: &str) -> String {
        match self {
            SqlAt::Arg(n) => format!("{kind} in {} command line argument:", ordinal(*n)),
            SqlAt::Line(None, n) => format!("{kind} near line {n}:"),
            SqlAt::Line(Some(f), n) => format!("{kind} near line {n} of {f}:"),
        }
    }
}

/// SQLite's `%r` format: `1st`, `2nd`, `3rd`, `4th`, `11th`, `21st`.
pub fn ordinal(n: usize) -> String {
    let x = n % 10;
    let suffix = if x >= 4 || x == 0 || (n / 10) % 10 == 1 {
        "th"
    } else {
        ["", "st", "nd", "rd"][x]
    };
    format!("{n}{suffix}")
}

/// The pin's error line for a statement's error message `m` (as
/// `run_statement` words it: `in prepare, ...` for a prepare error, the
/// bare message for a step error; `stepping, ...` is the pin's when a
/// finalize fails unreported, which hipp never has).
pub fn sql_error_line(at: &SqlAt, m: &str) -> String {
    let (kind, tail) = if let Some(t) = m.strip_prefix("in prepare, ") {
        ("Parse error", t)
    } else if let Some(t) = m.strip_prefix("stepping, ") {
        ("Runtime error", t)
    } else {
        ("Error", m)
    };
    format!("{} {tail}", at.prefix(kind))
}

/// Whether an open error says the file is not a database (the pin's
/// `SQLITE_NOTADB`, which it reports only once a page is read).
pub fn not_a_database(e: &str) -> bool {
    // (`open_db` reports the error's message: `BadMagic`,
    // `TruncatedHeader` and `UnsupportedPageSize` all read so.)
    e == "file is not a database"
}

/// The database cannot be had: a file that does not open ends the shell,
/// as the pin's `open_db` does.
fn cannot_open(e: &str) -> Fault {
    err!("Error: {e}");
    if crate::files::no_such_database(e) {
        Fault::Exit(1)
    } else {
        Fault::Said
    }
}

/// What the input loop does after a dot-command.
pub enum Flow {
    Continue,
    /// `.quit`, `.exit`, `.exit 0`: stop reading this input (the
    /// program, at the top).
    Quit,
    /// `.exit N`: end the program with status N (its low byte).
    ExitWith(u8),
}

/// What a dot-command comes to.
pub type Done = Result<Flow, Fault>;

/// The dot-commands in the order the pin looks for them, each with the
/// shortest prefix of it the pin takes (its whole length: no prefix).
/// Those the pin's own build leaves out (`.archive`, `.dbinfo`,
/// `.recover`, `.session`, ...) are unknown here as there.
const COMMANDS: &[(&str, usize)] = &[
    ("auth", 1),
    ("backup", 3),
    ("save", 3),
    ("bail", 3),
    ("binary", 3),
    ("breakpoint", 3),
    ("cd", 2),
    ("changes", 3),
    ("check", 3),
    ("clone", 1),
    ("connection", 1),
    ("crlf", 4),
    ("crnl", 4),
    ("databases", 2),
    ("dbconfig", 3),
    ("dbtotxt", 3),
    ("diskused", 8),
    ("dump", 1),
    ("echo", 1),
    ("eqp", 1),
    ("exit", 1),
    ("explain", 1),
    ("expert", 1),
    ("filectrl", 1),
    ("fullschema", 1),
    ("headers", 1),
    ("help", 1),
    ("import", 1),
    ("imposter", 1),
    ("indices", 1),
    ("indexes", 1),
    ("intck", 1),
    ("limits", 5),
    ("lint", 3),
    ("load", 1),
    ("log", 1),
    ("mode", 1),
    ("nonce", 5),
    ("nullvalue", 1),
    ("open", 2),
    ("output", 1),
    ("once", 1),
    ("excel", 5),
    ("www", 3),
    ("parameter", 3),
    ("print", 3),
    ("progress", 3),
    ("prompt", 1),
    ("quit", 1),
    ("read", 3),
    ("restore", 3),
    ("scanstats", 1),
    ("scanstatus", 1),
    ("schema", 1),
    ("selecttrace", 11),
    ("treetrace", 9),
    ("selftest", 4),
    ("separator", 1),
    ("sha3sum", 4),
    ("shell", 1),
    ("system", 1),
    ("show", 1),
    ("stats", 1),
    ("tables", 2),
    ("testcase", 8),
    ("testctrl", 8),
    ("timeout", 5),
    ("timer", 5),
    ("trace", 1),
    ("version", 1),
    ("vfsinfo", 1),
    ("vfslist", 1),
    ("vfsname", 1),
    ("wheretrace", 1),
    ("width", 1),
];

/// The command a dot-command's first word (its name, without the `.`)
/// names.
pub fn command(w: &str) -> Option<&'static str> {
    COMMANDS
        .iter()
        .find(|(name, min)| w.len() >= *min && name.starts_with(w))
        .map(|(name, _)| *name)
}

/// Input being read: standard input, a `.read` file or a pipe.
pub struct Source {
    from: Box<dyn BufRead>,
}

impl Source {
    pub fn new(from: Box<dyn BufRead>) -> Source {
        Source { from }
    }

    /// The next line with its line end, `None` at the end.
    pub fn raw_line(&mut self) -> Option<Vec<u8>> {
        let mut line = Vec::new();
        match self.from.read_until(b'\n', &mut line) {
            Ok(n) if n > 0 => Some(line),
            Ok(_) => None,
            Err(e) => {
                err!("Error: {e}");
                None
            }
        }
    }

    /// The next line of input without its line end (`local_getline`).
    /// A NUL ends what is read of its line, and the next line goes on
    /// from there, as in the pin's C strings.
    fn line(&mut self) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let Some(mut line) = self.raw_line() else {
                return (!out.is_empty()).then_some(out);
            };
            if let Some(nul) = line.iter().position(|c| *c == 0) {
                out.extend_from_slice(&line[..nul]);
                continue;
            }
            if line.last() == Some(&b'\n') {
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
            }
            out.append(&mut line);
            return Some(out);
        }
    }
}

/// The CPU seconds this process has used, user and system (Linux:
/// `/proc/self/stat`; elsewhere 0).
fn cpu_times() -> (f64, f64) {
    let Ok(s) = std::fs::read_to_string("/proc/self/stat") else {
        return (0.0, 0.0);
    };
    let Some(rest) = s.rsplit_once(')').map(|(_, r)| r) else {
        return (0.0, 0.0);
    };
    let f: Vec<&str> = rest.split_whitespace().collect();
    let tick = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) / 100.0;
    (tick(11), tick(12))
}

/// One of the connections `.connection` switches between.
#[derive(Default)]
pub struct Slot {
    pub db: Option<Db>,
    /// The database's name as given; `None` when none was.
    pub path: Option<String>,
    pub limits: crate::Limits,
}

/// The session: the database (opened when input first needs it), the
/// settings and where output goes.
pub struct Shell {
    pub slots: [Slot; CONNECTIONS],
    pub active: usize,
    /// How databases are opened.
    pub opening: Opening,
    pub io: Io,
    pub bail: bool,
    /// `--error-prefix`, or the command-line argument being run: what
    /// a dot-command's error starts with in place of the input's line.
    pub prefix: Option<String>,
    /// The name of the input being read, `None` for standard input.
    pub source: Option<String>,
    /// The line of the input being read.
    pub line: usize,
    pub input: Option<Source>,
    /// How many inputs are being read, one inside another.
    nesting: usize,
    /// The first input is a terminal: prompts before each line.
    pub interactive: bool,
    pub prompts: Prompts,
    pub tests: Tests,
    /// `-backslash`: SQL has its backslash escapes resolved.
    pub backslash: bool,
    /// The exit status a failed one-shot argument ends with, when not
    /// 1 (`.fullschema` on a file that is not a database: 26).
    pub fail_code: Option<u8>,
    /// The shell ended at once (`.exit N`), with no more to say.
    pub gone: bool,
    /// The databases (`main`, attached names) a write transaction the
    /// pin would hold has touched (`track_txn`).
    wtx: Vec<String>,
}

impl Shell {
    pub fn new(tty: bool) -> Shell {
        Shell {
            slots: Default::default(),
            active: 0,
            opening: Opening::default(),
            io: Io {
                modes: Modes::new(tty),
                out: Output::new(),
                changes: false,
                timer: Timer::Off,
                last_time: 0.0,
                params: Params::new(),
                trace: Trace::default(),
            },
            bail: false,
            prefix: None,
            source: None,
            line: 0,
            input: None,
            nesting: 0,
            interactive: false,
            prompts: Prompts::default(),
            tests: Tests::default(),
            backslash: false,
            fail_code: None,
            gone: false,
            wtx: Vec::new(),
        }
    }

    /// The database's name as given.
    pub fn path(&self) -> Option<&str> {
        self.slots[self.active].path.as_deref()
    }

    /// The database, if it is open.
    pub fn opened(&mut self) -> Option<&mut Db> {
        self.slots[self.active].db.as_mut()
    }

    /// Print `line` when `.echo` is on.
    pub fn echo(&mut self, line: &[u8]) {
        if self.io.modes.now.echo {
            self.io.out.echo(line);
        }
    }

    /// Where a dot-command's error is (`shellErrorLocation`).
    pub fn location(&self) -> String {
        match (&self.prefix, &self.source) {
            (Some(p), _) => p.clone(),
            (None, None) => format!("line {}:", self.line),
            (None, Some(f)) => format!("{f}:{}:", self.line),
        }
    }

    /// The end of a session: output flushed (a file closed), temporary
    /// files removed.
    pub fn finish(&mut self) {
        let Io { modes, out, .. } = &mut self.io;
        out.reset(modes);
        out.clear_temps(true);
        let _ = out.flush();
    }

    /// Run one chunk of SQL (the pin's `runOneSqlLine`): its
    /// statements in order up to the first error, timed by `.timer`,
    /// followed by the `.changes` line. `Err` when one failed (its
    /// message printed).
    pub fn sql(&mut self, chunk: &[u8], at: &SqlAt) -> Result<(), Fault> {
        let resolved;
        let chunk = if self.backslash {
            resolved = crate::args::resolve_backslashes(chunk);
            &resolved
        } else {
            chunk
        };
        let chunk = match crate::scan::text(chunk, self.io.modes.now.wants_names()) {
            Ok(t) => t,
            Err(e) => {
                return fail(sql_error_line(at, &format!("in prepare, {e}")));
            }
        };
        let chunk = chunk.as_ref();
        if let Err(e) = self.db() {
            if not_a_database(&e) {
                return fail(sql_error_line(at, &format!("in prepare, {e} (26)")));
            }
            return Err(cannot_open(&e));
        }
        let t0 = (self.io.timer != Timer::Off).then(|| (std::time::Instant::now(), cpu_times()));
        let mut res = Ok(());
        // (Each statement's place in the chunk: the pin shows the text
        // from the statement on in an error's context lines.)
        let mut cursor = 0usize;
        for s in &crate::split_statements(chunk) {
            let place = chunk[cursor..]
                .find(s.as_str())
                .map_or(cursor, |p| cursor + p);
            cursor = place + s.len();
            if crate::no_sql(s) {
                continue;
            }
            let sql = s.trim_start();
            let rest = chunk.get(place + (s.len() - sql.len())..).unwrap_or(sql);
            let io = &mut self.io;
            let r = match self.slots[self.active].db.as_mut() {
                Some(db) => block_on(crate::run_statement(&mut db.conn, sql, rest, io)),
                None => Ok(()),
            };
            self.track_txn(sql, r.is_ok());
            if let Err(e) = r {
                err!("{}", sql_error_line(at, &e));
                res = Err(Fault::Said);
                break;
            }
        }
        if let Some((t, (u0, s0))) = t0 {
            let (u1, s1) = cpu_times();
            self.io.last_time = t.elapsed().as_secs_f64();
            let _ = writeln!(
                self.io.out,
                "Run Time: real {:.6} user {:.6} sys {:.6}",
                self.io.last_time,
                (u1 - u0).max(0.0),
                (s1 - s0).max(0.0)
            );
            if self.io.timer == Timer::Once {
                self.io.timer = Timer::Off;
            }
        }
        if res.is_ok() && self.io.changes {
            let (c, t) = match self.slots[self.active].db.as_ref() {
                Some(db) => (db.conn.changes(), db.conn.total_changes()),
                None => (0, 0),
            };
            let _ = writeln!(self.io.out, "changes: {c}   total_changes: {t}");
        }
        res
    }

    /// After a chunk of SQL: a `.once` output and a `--once` mode end.
    pub fn sql_done(&mut self) {
        let Io { modes, out, .. } = &mut self.io;
        out.sql_done(modes);
        modes.sql_done();
    }

    /// Follow the write transactions the pin opens where hipp writes
    /// nothing, so a fresh file gets its page 1 as on the pin when one
    /// commits (`lazy::LazyFile::commit_empty`): `BEGIN IMMEDIATE` /
    /// `EXCLUSIVE` (every database file), `PRAGMA [schema.]
    /// incremental_vacuum`, and `schema_version` / `default_cache_size`
    /// set (that schema's file). Ended by a `ROLLBACK` (or a failed
    /// statement) they write nothing.
    fn track_txn(&mut self, stmt: &str, ok: bool) {
        let Some(Db { conn: c }) = self.slots[self.active].db.as_mut() else {
            return;
        };
        let word: String = stmt
            .chars()
            .take_while(char::is_ascii_alphabetic)
            .collect::<String>()
            .to_ascii_lowercase();
        if ok && (word == "begin" || word == "pragma") {
            let arena = hipp::arena::Arena::new(hipp::Scope::Statement, 0, 1 << 20);
            let ast = hipp::sql::parser::parse::<()>(
                stmt.as_bytes(),
                &arena,
                hipp::sql::parser::Limits::PIN,
            );
            match ast {
                Ok(hipp::sql::ast::Ast::BeginImmediate { .. }) => {
                    self.wtx.push("main".to_string());
                    let mut i = 0;
                    while let Some((n, _)) = c.attached_db(i) {
                        self.wtx
                            .push(String::from_utf8_lossy(n).to_ascii_lowercase());
                        i += 1;
                    }
                }
                Ok(hipp::sql::ast::Ast::Pragma {
                    schema,
                    name,
                    value,
                    ..
                }) => {
                    let text = |h: hipp::arena::ABytes| {
                        arena
                            .slice_at(h.pos as usize, h.len as usize)
                            .unwrap_or(&[])
                            .to_ascii_lowercase()
                    };
                    let name = text(name);
                    let writes = name == b"incremental_vacuum"
                        || (value.is_some()
                            && (name == b"schema_version" || name == b"default_cache_size"));
                    let db = schema.map_or_else(
                        || "main".to_string(),
                        |s| String::from_utf8_lossy(&text(s)).into_owned(),
                    );
                    if writes && db != "temp" {
                        self.wtx.push(db);
                    }
                }
                _ => {}
            }
        }
        if self.wtx.is_empty() || c.in_explicit_transaction() {
            return;
        }
        let dbs = std::mem::take(&mut self.wtx);
        if !ok || word == "rollback" {
            return;
        }
        for d in dbs {
            if d == "main" {
                // (Its page size and encoding are fixed from now on, as
                // after the pin's commit.)
                c.pager_mut().fix_layout();
                c.storage().commit_empty();
                // (With file locks the library commits it itself.)
                continue;
            }
            let mut i = 0;
            while let Some((n, a)) = c.attached_db(i) {
                if n.eq_ignore_ascii_case(d.as_bytes()) {
                    a.storage().commit_empty();
                }
                i += 1;
            }
        }
    }

    /// One dot-command line. `Err`: it failed, and its message is
    /// printed.
    pub fn meta(&mut self, line: &[u8]) -> Done {
        let args = Args::parse(line);
        self.io.out.clear_temps(false);
        let r = match args.get(0) {
            Some(word) => self.command(word, &args),
            None => return Ok(Flow::Continue),
        };
        let r = r.or_else(|e| match e {
            Fault::Exit(n) => Ok(Flow::ExitWith(n)),
            Fault::Said => Err(Fault::Said),
            Fault::Arg(e) => {
                err!("{}", args.error(&self.location(), &e));
                Err(Fault::Said)
            }
        });
        let Io { modes, out, .. } = &mut self.io;
        out.command_done(modes);
        r
    }

    fn command(&mut self, word: &str, args: &Args) -> Done {
        let Some(cmd) = command(word) else {
            return fail(format_args!(
                "Error: unknown command or invalid arguments:  \"{word}\". Enter \".help\" for help"
            ));
        };
        let n = args.len();
        let arg = args.get(1).unwrap_or("");
        match cmd {
            "bail" | "changes" | "echo" => {
                if n != 2 {
                    return fail(format_args!("Usage: .{cmd} on|off"));
                }
                let v = boolean_value(arg);
                match cmd {
                    "bail" => self.bail = v,
                    "changes" => self.io.changes = v,
                    _ => self.io.modes.now.echo = v,
                }
            }
            "binary" => return fail("The \".binary\" command is deprecated."),
            // (Hooks for a debugger, and tracing the pin's build has
            // compiled out: they do nothing there either.)
            "breakpoint" | "selecttrace" | "treetrace" | "wheretrace" => {}
            "crlf" | "crnl" => {
                if n == 2 {
                    boolean_value(arg);
                }
                err!("crlf is OFF");
            }
            "eqp" => {
                if n != 2 {
                    return fail("Usage: .eqp off|on|trace|trigger|full");
                }
                if arg == "full" || arg == "trigger" {
                    return fail(format_args!("Error: .eqp {arg} is not supported by hipp"));
                }
                self.io.modes.now.eqp = boolean_value(arg);
            }
            "explain" => {
                if n >= 2 {
                    self.io.modes.now.explain = arg == "auto" || boolean_value(arg);
                }
            }
            "version" => {
                let out = &mut self.io.out;
                let _ = writeln!(out, "SQLite {}", crate::version_line_long());
                let _ = writeln!(out, "rustc ({}-bit)", usize::BITS);
            }
            "timer" => {
                if n != 2 {
                    return fail("Usage: .timer on|off|once");
                }
                self.io.timer = if arg == "once" {
                    Timer::Once
                } else if boolean_value(arg) {
                    Timer::On
                } else {
                    Timer::Off
                };
            }
            "timeout" => {
                let ms = if n >= 2 { integer_value(arg) } else { 0 };
                // (An `int` there, and one below 1 means no wait.)
                let ms = u32::try_from(ms as i32).unwrap_or(0);
                self.need_db()?.conn.set_busy_timeout(ms);
            }
            "headers" => {
                if n != 2 {
                    return fail("Usage: .headers off|on|always");
                }
                self.io.modes.now.headers(if arg == "always" {
                    Switch::Always
                } else {
                    Switch::of(boolean_value(arg))
                });
            }
            "nullvalue" => {
                if n != 2 {
                    return fail("Usage: .nullvalue STRING");
                }
                self.io.modes.now.spec.null = Some(args.bytes(1).to_vec());
            }
            "separator" => {
                let spec = &mut self.io.modes.now.spec;
                if n >= 2 {
                    spec.colsep = Some(args.bytes(1).to_vec());
                }
                if n >= 3 {
                    spec.rowsep = Some(args.bytes(2).to_vec());
                }
                if !(2..=3).contains(&n) {
                    return fail("Usage: .separator COL ?ROW?");
                }
            }
            "width" => {
                self.io.modes.now.spec.widths = args.words()[1..]
                    .iter()
                    .map(|w| integer_value(w).clamp(-MAX_WIDTH, MAX_WIDTH))
                    .collect();
            }
            "print" => {
                let words: Vec<&[u8]> = (1..n).map(|i| args.bytes(i)).collect();
                let _ = self.io.out.write_all(&words.join(&b' '));
                let _ = self.io.out.write_all(b"\n");
            }
            "help" => {
                let text = crate::help::help(args.get(1));
                let _ = self.io.out.write_all(text.as_bytes());
            }
            "show" => {
                if n != 1 {
                    return fail("Usage: .show");
                }
                self.show();
            }
            "stats" => self.stats(args)?,
            "scanstats" | "scanstatus" => {
                if n != 2 {
                    return fail("Usage: .scanstats on|off|est");
                }
                if !matches!(arg, "vm" | "est") {
                    boolean_value(arg);
                }
                err!("Warning: .scanstats not available in this build.");
            }
            "mode" => {
                let Io { modes, out, .. } = &mut self.io;
                modes.command(args, out)?;
            }
            "output" | "once" | "excel" | "www" => {
                let Io { modes, out, .. } = &mut self.io;
                out.command(args, modes, &mut self.prefix)?;
            }
            "prompt" => self.prompts.command(args, &mut self.io.out)?,
            "testcase" => self.testcase(args)?,
            "check" => self.check(args)?,
            "read" => return self.read(args),
            "exit" => {
                return Ok(match integer_value(arg) {
                    v if v as i32 == 0 => Flow::Quit,
                    v => Flow::ExitWith(v as u8),
                });
            }
            "quit" => return Ok(Flow::Quit),
            "cd" => {
                if n != 2 {
                    return fail("Usage: .cd DIRECTORY");
                }
                if std::env::set_current_dir(arg).is_err() {
                    return fail(format_args!("Cannot change to directory \"{arg}\""));
                }
            }
            "shell" | "system" => {
                if n < 2 {
                    return fail("Usage: .system COMMAND");
                }
                let words: Vec<String> = args.words()[1..]
                    .iter()
                    .map(|w| {
                        if w.contains(' ') {
                            format!("\"{w}\"")
                        } else {
                            w.clone()
                        }
                    })
                    .collect();
                let _ = self.io.out.flush();
                let status = crate::output::system(&words.join(" "));
                if status != 0 {
                    err!("System command returns {status}");
                }
            }
            "log" => {
                if n != 2 {
                    return fail("Usage: .log FILENAME");
                }
                if arg != "off" {
                    return fail("Error: .log is not supported by hipp");
                }
            }
            "nonce" => {
                if n != 2 {
                    return fail("Usage: .nonce NONCE");
                }
                // (No `-nonce` is ever set, so none is right.)
                err!("line {}: incorrect nonce: \"{arg}\"", self.line);
                return Ok(Flow::ExitWith(1));
            }
            "open" => self.open(args)?,
            "connection" => self.connection(args)?,
            "backup" | "save" => self.backup(args)?,
            "restore" => self.restore(args)?,
            "clone" => self.clone_to(args)?,
            "dbtotxt" => self.dbtotxt()?,
            "import" => self.import(args)?,
            "sha3sum" => self.sha3sum(args)?,
            "selftest" => self.selftest(args)?,
            "trace" => {
                self.need_db()?;
                self.io.trace.command(args)?;
            }
            "auth" | "dbconfig" | "diskused" | "expert" | "filectrl" | "imposter" | "intck"
            | "lint" | "load" | "progress" | "testctrl" | "vfsinfo" | "vfslist" | "vfsname" => {
                return fail(format_args!("Error: .{cmd} is not supported by hipp"));
            }
            _ => self.db_meta(cmd, args)?,
        }
        Ok(Flow::Continue)
    }

    /// `.stats`: only turning it off, which it always is.
    fn stats(&mut self, args: &Args) -> Result<(), Fault> {
        const KNOWN: [&str; 14] = [
            "stmt", "xstmt", "vmstep", "mem", "xmem", "io", "all", "reset", "once", "on", "yes",
            "ON", "YES", "1",
        ];
        let mut on = args.len() == 1;
        for (i, z) in args.words().iter().enumerate().skip(1) {
            match crate::args::option_name(z).unwrap_or(z) {
                "off" | "no" | "OFF" | "NO" | "0" => on = false,
                z if KNOWN.contains(&z) => on = true,
                z if z.starts_with(|c: char| c.is_ascii_digit()) => on = boolean_value(z),
                _ => return Err(ArgError::new(i, "unknown argument").into()),
            }
        }
        if on {
            return fail("Error: .stats is not supported by hipp");
        }
        Ok(())
    }

    /// `.show`.
    fn show(&mut self) {
        let m = &self.io.modes.now;
        let s = &m.spec;
        let text = |v: &Option<Vec<u8>>| {
            String::from_utf8_lossy(&crate::render::c_string(v.as_deref().unwrap_or(b"")))
                .into_owned()
        };
        let on = |v: bool| if v { "on" } else { "off" }.to_string();
        let widths: String = s.widths.iter().map(|w| format!("{w} ")).collect();
        let lines = [
            ("echo", on(m.echo)),
            ("eqp", on(m.eqp)),
            (
                "explain",
                if m.explain { "auto" } else { "off" }.to_string(),
            ),
            ("headers", m.titles_word().to_string()),
            // (The pin means to add `--wrap` and more for a columnar mode,
            // but asks a field it sets only while a result is shown.)
            ("mode", m.name().to_string()),
            ("nullvalue", text(&s.null)),
            ("output", self.io.out.name().to_string()),
            ("colseparator", text(&s.colsep)),
            ("rowseparator", text(&s.rowsep)),
            ("stats", "off".to_string()),
            ("width", widths),
            ("filename", self.path().unwrap_or("").to_string()),
        ];
        for (name, value) in lines {
            let _ = writeln!(self.io.out, "{name:>12}: {value}");
        }
    }

    /// The database, opened now; the command fails if it cannot be.
    pub fn need_db(&mut self) -> Result<&mut Db, Fault> {
        match self.db() {
            Ok(_) => {}
            Err(e) => return Err(cannot_open(&e)),
        }
        self.opened().ok_or(Fault::Said)
    }

    /// A dot-command that reads the database.
    fn db_meta(&mut self, cmd: &str, args: &Args) -> Result<(), Fault> {
        let cmd = if cmd == "indices" { "indexes" } else { cmd };
        crate::db_precheck(cmd, args)?;
        if let Err(e) = self.db() {
            // A file that is not a database: the pin opens it without
            // reading it, so the commands that need no page of it, or
            // shrug off the error, carry on (v0.17 review fix).
            if not_a_database(&e) {
                match cmd {
                    "tables" | "indexes" => return Ok(()),
                    "limits" => {
                        return crate::limits(args, &mut self.slots[self.active], &mut self.io);
                    }
                    "databases" => {
                        // (The file's full name as `FileStorage` makes it.)
                        let path = self.path().unwrap_or("");
                        let full = std::fs::canonicalize(path)
                            .map_or_else(|_| path.to_string(), |p| p.display().to_string());
                        let full = if full.is_empty() { "\"\"" } else { &full };
                        let _ = writeln!(self.io.out, "main: {full} r/w");
                        return Ok(());
                    }
                    "fullschema" => {
                        // (Its statistics query fails: SQLITE_NOTADB,
                        // 26, the one-shot exit status.)
                        let _ = self.io.out.write_all(b"/* No STAT tables available */\n");
                        self.fail_code = Some(26);
                        return Err(Fault::Said);
                    }
                    _ => {}
                }
            }
            return Err(cannot_open(&e));
        }
        if cmd == "limits" {
            return crate::limits(args, &mut self.slots[self.active], &mut self.io);
        }
        let io = &mut self.io;
        match self.slots[self.active].db.as_mut() {
            Some(db) => {
                let read_only = db.is_read_only();
                block_on(crate::db_command(&mut db.conn, cmd, args, io, read_only))
            }
            None => Ok(()),
        }
    }

    /// `.read FILE`: the file as input, its errors this command's.
    fn read(&mut self, args: &Args) -> Done {
        let (2, Some(file)) = (args.len(), args.get(1)) else {
            return fail("Usage: .read FILE");
        };
        let _ = self.io.out.flush();
        let Some(input) = source(file) else {
            return fail(format_args!("Error: cannot open \"{file}\""));
        };
        let name = if file.starts_with('|') {
            "<pipe>"
        } else {
            file
        };
        let (errs, flow) = self.read_from(input, name);
        match flow {
            Flow::ExitWith(_) => Ok(flow),
            _ if errs > 0 => Err(Fault::Said),
            _ => Ok(Flow::Continue),
        }
    }

    /// Run the input `name` names, then go on with the one before it.
    pub fn read_from(&mut self, input: Source, name: &str) -> (usize, Flow) {
        let before = self.input.replace(input);
        let r = self.process(Some(name));
        self.input = before;
        r
    }

    /// The pin's `process_input`: dot-command lines (a first character
    /// `.` between statements), `#` lines skipped, SQL gathered into
    /// chunks that end on a `;` and run as one, a line of only blanks
    /// and comments dropped; `.echo` prints each as it is read. `name`:
    /// the `.read` file the lines come from (`None`: standard input).
    /// Returns the errors seen and how the input ended.
    pub fn process(&mut self, name: Option<&str>) -> (usize, Flow) {
        if self.nesting >= MAX_NESTING {
            err!(
                "{}: Input nesting limit ({MAX_NESTING}) reached at line {}. Check recursion.",
                name.unwrap_or("<stdin>"),
                self.line
            );
            return (1, Flow::Continue);
        }
        self.nesting += 1;
        let source = std::mem::replace(&mut self.source, name.map(str::to_string));
        let line = std::mem::take(&mut self.line);
        let r = self.lines(name);
        self.nesting -= 1;
        self.source = source;
        self.line = line;
        r
    }

    fn lines(&mut self, name: Option<&str>) -> (usize, Flow) {
        let prompts = self.interactive && self.nesting == 1;
        let mut errs = 0usize;
        let mut sql: Vec<u8> = Vec::new();
        let mut scan = Scan::default();
        let mut start = 0usize;
        while errs == 0 || !self.bail || prompts {
            let _ = self.io.out.flush();
            if prompts {
                let prompt = self.prompt(&sql);
                self.io.out.uncaptured(&prompt);
                let _ = self.io.out.flush();
            }
            let Some(line) = self.input.as_mut().and_then(Source::line) else {
                if prompts {
                    let _ = self.io.out.write_all(b"\n");
                }
                break;
            };
            self.line += 1;
            if sql.is_empty() {
                if Scan::default().line(&line).white() {
                    self.echo(&line);
                    continue;
                }
                if line.starts_with(b".") || line.starts_with(b"#") {
                    self.echo(&line);
                    if line.starts_with(b"#") {
                        continue;
                    }
                    match self.meta(&line) {
                        Ok(Flow::Continue) => {}
                        Ok(f) => return (errs, f),
                        Err(_) => errs += 1,
                    }
                    continue;
                }
                start = self.line;
                sql = line.trim_ascii_start().to_vec();
            } else {
                sql.push(b'\n');
                sql.extend_from_slice(&line);
            }
            scan = scan.line(&line);
            if scan.semi_term() && complete(&sql) {
                let chunk = std::mem::take(&mut sql);
                scan = Scan::default();
                self.echo(&chunk);
                let at = SqlAt::Line(name.map(str::to_string), start);
                match self.sql(&chunk, &at) {
                    Err(Fault::Exit(n)) => return (errs, Flow::ExitWith(n)),
                    r => errs += usize::from(r.is_err()),
                }
                self.sql_done();
            } else if scan.white() {
                let chunk = std::mem::take(&mut sql);
                scan = Scan::default();
                self.echo(&chunk);
            }
        }
        if !sql.is_empty() {
            self.echo(&sql);
            let at = SqlAt::Line(name.map(str::to_string), start);
            match self.sql(&sql, &at) {
                Err(Fault::Exit(n)) => return (errs, Flow::ExitWith(n)),
                r => errs += usize::from(r.is_err()),
            }
        }
        (errs, Flow::Continue)
    }
}

/// Open a file, or the output of a `|command`, as input.
pub fn source(file: &str) -> Option<Source> {
    if let Some(cmd) = file.strip_prefix('|') {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .stderr(std::process::Stdio::inherit())
            .output()
            .ok()?;
        return Some(Source::new(Box::new(std::io::Cursor::new(out.stdout))));
    }
    // (A directory opens, and fails only when read.)
    let f = std::fs::File::open(file).ok()?;
    f.metadata().ok().filter(|m| !m.is_dir())?;
    Some(Source::new(Box::new(std::io::BufReader::new(f))))
}
