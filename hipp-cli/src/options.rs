//! The command line, `[OPTIONS] [FILENAME [SQL...]]`: `main` of SQLite
//! 3.54.1's `shell.c` (v0.17, #65). Its options are read twice, first
//! the ones that say how the database is opened, then, after the
//! database and the start-up file are, the ones that set the session up
//! and the `-cmd` commands, in order.

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use crate::args::{Fault, boolean_value, integer_value};
use crate::err;
use crate::mode::Modes;
use crate::render::{Esc, Switch};
use crate::shell::{self, Flow, Shell, SqlAt};

/// The options hipp does not take: it has no VFSes, no safe mode, no
/// memory tracing.
const REFUSED: [&str; 8] = [
    "-append",
    "-eqpfull",
    "-memtrace",
    "-pcachetrace",
    "-safe",
    "-stats",
    "-vfs",
    "-vfstrace",
];

/// The options that name a mode.
const MODES: [&str; 13] = [
    "ascii", "box", "column", "csv", "html", "json", "line", "list", "markdown", "psql", "quote",
    "table", "tabs",
];

/// What the first reading of the command line finds.
#[derive(Default)]
struct First {
    file: Option<String>,
    /// The arguments after the database: SQL, dot-commands and script
    /// files, each with its index.
    commands: Vec<(usize, String)>,
    /// Where `--` or `-` ended the options.
    end: usize,
    init: Option<String>,
    no_init: bool,
    batch: bool,
}

/// Why the shell ends before its input does: its exit status.
struct Exit(u8);

/// The value of the option before argument `i`.
fn value(argv: &[String], i: usize) -> Result<&str, Exit> {
    argv.get(i).map(String::as_str).ok_or_else(|| {
        let name = |a: Option<&String>| a.cloned().unwrap_or_default();
        err!(
            "{}: Error: missing argument to {}",
            name(argv.first()),
            name(argv.last())
        );
        Exit(1)
    })
}

/// An option with one of its two dashes gone.
fn one_dash(z: &str) -> &str {
    if z.starts_with("--") { &z[1..] } else { z }
}

/// Whether a file is a script: named `.sql` or `.txt`, not empty and not
/// a database.
fn is_script(name: &str) -> bool {
    let Ok(meta) = std::fs::metadata(name) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if meta.len() == 0 || !(lower.ends_with(".sql") || lower.ends_with(".txt")) {
        return false;
    }
    let mut head = [0; 16];
    let database = meta.len() % 512 == 0
        && std::fs::File::open(name).is_ok_and(|mut f| f.read_exact(&mut head).is_ok())
        && head == *b"SQLite format 3\0";
    !database
}

/// The first reading: how to open the database, and which it is.
fn first(argv: &[String], sh: &mut Shell) -> Result<First, Exit> {
    let mut f = First {
        end: argv.len(),
        ..First::default()
    };
    let how = &mut sh.opening.how;
    let mut i = 0;
    while let Some(arg) = argv.get(i + 1) {
        i += 1;
        if !arg.starts_with('-') || i > f.end {
            if f.file.is_none() && !is_script(arg) {
                f.file = Some(arg.clone());
            } else {
                f.commands.push((i, arg.clone()));
            }
            continue;
        }
        match one_dash(arg) {
            "-" => f.end = i,
            "-separator" | "-nullvalue" | "-newline" | "-cmd" | "-heap" | "-threadsafe"
            | "-mmap" | "-nonce" => {
                i += 1;
                value(argv, i)?;
            }
            "-cmdline-edit" => {
                i += 1;
                boolean_value(value(argv, i)?);
            }
            "-init" => {
                i += 1;
                f.init = Some(value(argv, i)?.to_string());
            }
            "-batch" => f.batch = true,
            "-screenwidth" => {
                i += 1;
                let w = integer_value(value(argv, i)?);
                if w < 2 {
                    err!("minimum --screenwidth is 2");
                    return Err(Exit(1));
                }
                crate::term::set_width(w);
            }
            "-pagecache" | "-lookaside" => {
                value(argv, i + 1)?;
                i += 2;
                value(argv, i)?;
            }
            "-deserialize" => how.in_memory = true,
            "-maxsize" if i + 1 < argv.len() => {
                i += 1;
                sh.opening.max_size = integer_value(value(argv, i)?);
            }
            "-readonly" => how.read_only = true,
            // (The pin's open flags are then not empty, so it does not
            // add the one that creates a file.)
            "-nofollow" => (how.no_follow, how.existing) = (true, true),
            "-exclusive" | "-ifexists" => how.existing = true,
            "-noinit" => f.no_init = true,
            "-bail" => sh.bail = true,
            "-escape" if i + 1 < argv.len() => i += 1,
            "-test-argv" => {
                for (k, a) in argv.iter().enumerate() {
                    sh.io.out.console(&format!("argv[{k}] = \"{a}\"\n"));
                }
                return Err(Exit(0));
            }
            z if REFUSED.contains(&z) => {
                let argv0 = argv.first().map_or("", String::as_str);
                err!("{argv0}: Error: option not supported by hipp: {z}");
                return Err(Exit(1));
            }
            _ => {}
        }
    }
    Ok(f)
}

/// The start-up file: `-init`'s, or the user's `sqliterc`.
fn start_up(sh: &mut Shell, init: Option<&str>) -> Result<(), Exit> {
    let found = || {
        let config = match std::env::var_os("XDG_CONFIG_HOME") {
            Some(d) => Some(PathBuf::from(d)),
            None => user_home().map(|h| h.join(".config")),
        };
        config
            .map(|c| c.join("sqlite3/sqliterc"))
            .filter(|p| p.exists())
            .or_else(|| Some(user_home()?.join(".sqliterc")))
    };
    let Some(file) = init.map(PathBuf::from).or_else(found) else {
        err!("-- warning: cannot find home directory; cannot read ~/.sqliterc");
        return Ok(());
    };
    let name = file.to_string_lossy().into_owned();
    // (A `|` names no pipe here.)
    let input = std::fs::File::open(&file)
        .map(|f| shell::Source::new(Box::new(std::io::BufReader::new(f))));
    match input {
        Ok(input) => {
            if sh.interactive {
                err!("-- Loading resources from {name}");
            }
            let (errs, flow) = sh.read_from(input, &name);
            match flow {
                Flow::ExitWith(n) => return Err(Exit(n)),
                _ if errs > 0 && sh.bail => return Err(Exit(1)),
                _ => {}
            }
        }
        Err(_) if init.is_some() => {
            err!("cannot open: \"{name}\"");
            if sh.bail {
                return Err(Exit(1));
            }
        }
        Err(_) => {}
    }
    Ok(())
}

/// The home directory the system has on record for the user, else
/// `HOME`'s (`find_home_dir`).
fn user_home() -> Option<PathBuf> {
    #[cfg(unix)]
    let on_record = || {
        use std::os::unix::fs::MetadataExt;
        let uid = std::fs::metadata("/proc/self").ok()?.uid().to_string();
        let users = std::fs::read_to_string("/etc/passwd").ok()?;
        users.lines().find_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f.get(2) == Some(&uid.as_str()))
                .then(|| f.get(5).map(PathBuf::from))
                .flatten()
        })
    };
    #[cfg(not(unix))]
    let on_record = || None;
    on_record().or_else(crate::output::home)
}

/// The second reading: the options that set the session up, in order.
/// The status of the last `-cmd`, or the one the shell ends with.
fn second(argv: &[String], f: &First, sh: &mut Shell) -> Result<u8, Exit> {
    let mut status = 0;
    let mut i = 0;
    while let Some(arg) = argv.get(i + 1) {
        i += 1;
        if !arg.starts_with('-') || i >= f.end {
            continue;
        }
        let z = one_dash(arg);
        let mode = &mut sh.io.modes.now;
        if let Some(m) = MODES.iter().find(|m| z.strip_prefix('-') == Some(**m)) {
            mode.set(m);
            if *m == "csv" {
                mode.limits_off();
            }
            continue;
        }
        match z {
            "-init" | "-screenwidth" | "-heap" | "-mmap" => i += 1,
            // (Two, though all but the first two take one: the pin
            // skips the argument after it as well.)
            "-pagecache" | "-lookaside" | "-threadsafe" | "-nonce" | "-cmdline-edit" => i += 2,
            "-maxsize" if i + 1 < argv.len() => i += 1,
            "-escape" if i + 1 < argv.len() => {
                i += 1;
                let v = value(argv, i)?;
                mode.spec.esc = match v.to_ascii_lowercase().as_str() {
                    "auto" => Esc::Auto,
                    "off" => Esc::Off,
                    "ascii" => Esc::Ascii,
                    "symbol" => Esc::Symbol,
                    _ => {
                        err!(
                            "unknown control character escape mode \"{v}\" - choices: \
                             auto off ascii symbol"
                        );
                        return Err(Exit(1));
                    }
                };
            }
            "-separator" | "-newline" | "-nullvalue" => {
                i += 1;
                let v = Some(value(argv, i)?.as_bytes().to_vec());
                match z {
                    "-separator" => mode.spec.colsep = v,
                    "-newline" => mode.spec.rowsep = v,
                    _ => mode.spec.null = v,
                }
            }
            "-header" | "-noheader" => {
                let title = mode.spec.title;
                mode.headers(if z == "-header" {
                    Switch::Always
                } else {
                    Switch::Off
                });
                // (Unlike `.headers`, it leaves the titles' encoding.)
                mode.spec.title = title;
            }
            "-echo" => mode.echo = true,
            "-eqp" => mode.eqp = true,
            "-backslash" => sh.backslash = true,
            "-interactive" => sh.interactive = true,
            // (Read already, or, as in the pin's build, without effect.)
            "-deserialize" | "-readonly" | "-nofollow" | "-exclusive" | "-ifexists" | "-noinit"
            | "-bail" | "-batch" | "-utf8" | "-no-utf8" | "-no-rowid-in-view" | "-scanstats"
            | "-unsafe-testing" => {}
            "-version" => {
                sh.io.out.console(&format!("{}\n", crate::version_line()));
                return Err(Exit(0));
            }
            "-help" => {
                usage(argv.first().map_or("", String::as_str));
                return Err(Exit(0));
            }
            "-cmd" => {
                i += 1;
                let c = value(argv, i)?.to_string();
                if c.starts_with('.') {
                    status = match dot_command(sh, &c) {
                        Ok(n) if n > 0 && sh.bail => return Err(Exit(n)),
                        r => r?,
                    };
                } else {
                    status = sql(sh, &c, i)?;
                    if sh.bail {
                        return Err(Exit(status));
                    }
                }
            }
            _ => {
                let argv0 = argv.first().map_or("", String::as_str);
                err!("{argv0}: Error: unknown option: {z}");
                err!("Use -help for a list of options.");
                return Err(Exit(1));
            }
        }
    }
    Ok(status)
}

/// Run a dot-command of the command line: its status, `Err` if it ends
/// the shell.
fn dot_command(sh: &mut Shell, c: &str) -> Result<u8, Exit> {
    match sh.meta(c.as_bytes()) {
        Ok(Flow::Continue) => Ok(0),
        Ok(Flow::Quit) => Err(Exit(0)),
        Ok(Flow::ExitWith(n)) => {
            sh.gone = true;
            Err(Exit(n))
        }
        Err(_) => Ok(sh.fail_code.take().unwrap_or(1)),
    }
}

/// Run SQL of the command line, its `at`-th argument.
fn sql(sh: &mut Shell, c: &str, at: usize) -> Result<u8, Exit> {
    match sh.sql(c.as_bytes(), &SqlAt::Arg(at)) {
        Ok(()) => Ok(0),
        Err(Fault::Exit(n)) => {
            sh.gone = true;
            Err(Exit(n))
        }
        Err(_) => Ok(1),
    }
}

/// Run the arguments after the database in order, to the first that
/// fails.
fn commands(sh: &mut Shell, f: &First, mut status: u8) -> Result<u8, Exit> {
    for (at, c) in &f.commands {
        sh.echo(c.as_bytes());
        let mut last = false;
        if is_script(c) {
            // (A script's errors end the run, and not its status.)
            last = match shell::source(c).map(|input| sh.read_from(input, c)) {
                Some((_, Flow::ExitWith(n))) => {
                    sh.gone = true;
                    return Err(Exit(n));
                }
                Some((errs, _)) => errs > 0,
                None => true,
            };
        } else if c.starts_with('.') {
            sh.prefix = Some(format!("argv[{at}]:"));
            let source = sh.source.replace("<cmdline>".to_string());
            let r = dot_command(sh, c);
            sh.source = source;
            sh.prefix = None;
            status = r?;
        } else {
            status = sql(sh, c, *at)?;
            sh.io.modes.sql_done();
        }
        if status > 0 && !is_script(c) {
            break;
        }
        if c.starts_with('.') {
            sh.io.out.clear_temps(false);
        } else {
            sh.io.out.sql_done(&mut sh.io.modes);
        }
        if last {
            break;
        }
    }
    Ok(status)
}

/// Run standard input, with a banner and prompts on a terminal.
fn input(sh: &mut Shell, argv: &[String], tty: bool) -> Result<u8, Exit> {
    if sh.interactive {
        let mut banner = format!(
            "hipp version {} (SQLite {})\nEnter \".help\" for usage hints.\n",
            env!("CARGO_PKG_VERSION"),
            crate::version_line_long()
                .split(" hipp-")
                .next()
                .unwrap_or_default()
        );
        if argv.len() == 1 {
            let name = "transient in-memory database";
            let name = if tty {
                format!("\x1b[1m{name}\x1b[0m")
            } else {
                name.to_string()
            };
            banner.push_str(&format!(
                "Connected to a {name}.\nUse \".open FILENAME\" to reopen on a \
                 persistent database.\n"
            ));
        }
        sh.io.out.uncaptured(banner.as_bytes());
        open(sh)?;
    }
    sh.input = Some(shell::Source::new(Box::new(std::io::BufReader::new(
        std::io::stdin(),
    ))));
    match sh.process(None) {
        (_, Flow::ExitWith(n)) => {
            sh.gone = true;
            Err(Exit(n))
        }
        (errs, _) => Ok(u8::from(errs > 0)),
    }
}

/// Open the database now: one that cannot be opened ends the shell. (An
/// error in the file is reported with the first command that reads it,
/// as by the pin, which reads nothing before.)
fn open(sh: &mut Shell) -> Result<(), Exit> {
    match sh.db().map(|_| ()) {
        Err(e) if crate::files::no_such_database(&e) => {
            err!("Error: {e}");
            sh.gone = true;
            Err(Exit(1))
        }
        _ => Ok(()),
    }
}

/// Run the shell: its exit status.
pub fn run(argv: &[String]) -> u8 {
    let mut sh = Shell::new(false);
    let r = session(&mut sh, argv);
    let status = match r {
        Ok(n) | Err(Exit(n)) => n,
    };
    // The pin closes its databases at the end of `main` (v0.16: a
    // WAL-mode log is checkpointed and removed), then its output.
    let mut failed = false;
    for slot in &mut sh.slots {
        if let Some(db) = slot.db.take()
            && let Err(e) = db.close()
        {
            err!("Error: {e}");
            failed = true;
        }
    }
    sh.io.trace.closed(&mut sh.io.out);
    sh.finish();
    if sh.gone {
        return status;
    }
    if let Some(text) = sh.tests.summary() {
        sh.io.out.uncaptured(text.as_bytes());
        let _ = sh.io.out.flush();
        return u8::from(sh.tests.errors > 0);
    }
    if failed { 1 } else { status }
}

fn session(sh: &mut Shell, argv: &[String]) -> Result<u8, Exit> {
    let f = first(argv, sh)?;
    let stdin = f.commands.is_empty() && !f.batch && std::io::stdin().is_terminal();
    let stdout = !f.batch && std::io::stdout().is_terminal();
    sh.io.modes = Modes::new(stdin || stdout);
    sh.interactive = stdin;
    let file = f.file.clone().unwrap_or_else(|| ":memory:".to_string());
    let exists = Path::new(&file).exists();
    sh.slots[0].path = Some(file);
    if exists {
        open(sh)?;
    }
    if !f.no_init {
        start_up(sh, f.init.as_deref())?;
    }
    let status = second(argv, &f, sh)?;
    if f.commands.is_empty() {
        input(sh, argv, stdout)
    } else {
        sh.interactive = false;
        commands(sh, &f, status)
    }
}

/// `-help` (v0.17): the pin shell's usage text, to stderr, byte for
/// byte (its option list too: hipp refuses by name the few it does not
/// take).
fn usage(argv0: &str) {
    err!("Usage: {argv0} [OPTIONS] [FILENAME [SQL...]]");
    eprint!("{}", PIN_USAGE);
}

/// The pin's `-help` text after its first line.
const PIN_USAGE: &str = "FILENAME is the name of an SQLite database. A new database is created
if the file does not previously exist. Defaults to :memory:.
OPTIONS include:
   --                   treat no subsequent arguments as options
   -append              append the database to the end of the file
   -ascii               set '.mode ascii'
   -bail                stop after hitting an error
   -batch               force batch I/O
   -box                 set '.mode box'
   -cmd COMMAND         run \"COMMAND\" before reading stdin
   -cmdline-edit BOOL   enable or disable command-line editing
   -column              set '.mode column'
   -csv                 set '.mode csv -limits off'
   -deserialize         open the database using sqlite3_deserialize()
   -echo                print inputs before execution
   -escape T            ctrl-char escape; T is one of: symbol, ascii, off
   -init FILENAME       read/process named file
   -[no]header          turn headers on or off
   -help                show this message
   -html                set '.mode html'
   -ifexists            only open if database already exists
   -interactive         force interactive I/O
   -json                set '.mode json'
   -line                set '.mode line'
   -list                set '.mode list'
   -lookaside SIZE N    use N entries of SZ bytes for lookaside memory
   -markdown            set '.mode markdown'
   -maxsize N           maximum size for a --deserialize database
   -memtrace            trace all memory allocations and deallocations
   -mmap N              default mmap size set to N
   -newline SEP         set output row separator. Default: '\\n'
   -nofollow            refuse to open symbolic links to database files
   -noinit              Do not read the ~/.sqliterc file at startup
   -nonce STRING        set the safe-mode escape nonce
   -no-rowid-in-view    Disable rowid-in-view using sqlite3_config()
   -nullvalue TEXT      set text string for NULL values. Default ''
   -pagecache SIZE N    use N slots of SZ bytes each for page cache memory
   -pcachetrace         trace all page cache operations
   -quote               set '.mode quote'
   -readonly            open the database read-only
   -safe                enable safe-mode
   -screenwidth N       use N as the default screenwidth 
   -separator SEP       set output column separator. Default: '|'
   -stats               print memory stats before each finalize
   -table               set '.mode table'
   -tabs                set '.mode tabs'
   -unsafe-testing      allow unsafe commands and modes for testing
   -version             show SQLite version
   -vfs NAME            use NAME as the default VFS
   -vfstrace            enable tracing of all VFS calls
";
