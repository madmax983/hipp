//! `.help` (v0.17): the pinned shell's help text, verbatim (its `azHelp`
//! entries and the usage texts of its larger commands), and its lookup
//! rules. It lists every command the pin's build has, also the few hipp
//! refuses by name when they are run (`crate::shell`).

/// The pin's help entries (`azHelp`, as its build has them): for each
/// command a first line (`.name ...`, or `,name ...` for one the pin does
/// not list) and its detail lines (indented).
pub const ENTRIES: &str = r#".auth ON|OFF             Show authorizer callbacks
   Options:
     --deny GLOB           Return SQLITE_DENY if pattern matches
     --ignore GLOB         Return SQLITE_IGNORE if pattern matches
.backup ?DB? FILE        Backup DB (default "main") to FILE
   Options:
       --append            Use the appendvfs
       --async             Write to FILE without journal and fsync()
.bail on|off             Stop after hitting an error.  Default OFF
.cd DIRECTORY            Change the working directory to DIRECTORY
.changes on|off          Show number of rows changed by SQL
.check OPTIONS ...       Verify the results of a .testcase
.clone NEWDB             Clone data into NEWDB from the existing database
.connection [close] [#]  Open or close an auxiliary database connection
.crlf ?on|off?           Whether or not to use \r\n line endings
.databases               List names and files of attached databases
.dbconfig ?op? ?val?     List or change sqlite3_db_config() options
.dbtotxt                 Hex dump of the database file
.diskused ?SCHEMA?       Report database space and size stats
.dump ?OBJECTS?          Render database content as SQL
   Options:
     --data-only            Output only INSERT statements
     --newlines             Allow unescaped newline characters in output
     --nosys                Omit system tables (ex: "sqlite_stat1")
     --preserve-rowids      Include ROWID values in the output
   OBJECTS is a LIKE pattern for tables, indexes, triggers or views to dump
   Additional LIKE patterns can be given in subsequent arguments
.echo on|off             Turn command echo on or off
.eqp on|off|full|...     Enable or disable automatic EXPLAIN QUERY PLAN
   Other Modes:
      trigger               Like "full" but also show trigger bytecode
.excel                   Display the output of next command in spreadsheet
   --bom                   Put a UTF8 byte-order mark on intermediate file
.exit ?CODE?             Exit this program with return-code CODE
.expert                  EXPERIMENTAL. Suggest indexes for queries
.explain ?on|off|auto?   Change the EXPLAIN formatting mode.  Default: auto
.filectrl CMD ...        Run various sqlite3_file_control() operations
   --schema SCHEMA         Use SCHEMA instead of "main"
   --help                  Show CMD details
.fullschema ?--indent?   Show schema and the content of sqlite_stat tables
.headers on|off          Turn display of headers on or off
.help ?-all? ?PATTERN?   Show help text for PATTERN
.import FILE TABLE       Import data from FILE into TABLE
.imposter INDEX TABLE    Create imposter table TABLE on index INDEX
.indexes ?PATTERN?       Show names of indexes matching PATTERN
   -a|--all                Also show system-generated indexes
   --expr                  Show only expression indexes
   --sys                   Show only system-generated indexes
.intck ?STEPS?           Run an incremental integrity check on the db
.limit ?LIMIT? ?VAL?     Display or change the value of an SQLITE_LIMIT
.lint OPTIONS            Report potential schema issues.
     Options:
        fkey-indexes     Find missing foreign key indexes
.load FILE ?ENTRY?       Load an extension library
.log FILE|on|off         Turn logging on or off.  FILE can be stderr/stdout
.mode ?MODE? ?OPTIONS?   Set output mode
.nonce STRING            Suspend safe mode for one command if nonce matches
.nullvalue STRING        Use STRING in place of NULL values
.once ?OPTIONS? ?FILE?   Output for the next SQL command only to FILE
.open ?OPTIONS? ?FILE?   Close existing database and reopen FILE
     Options:
        --append        Use appendvfs to append database to the end of FILE
        --deserialize   Load into memory using sqlite3_deserialize()
        --hexdb         Load the output of "dbtotxt" as an in-memory db
        --ifexist       Only open if FILE already exists
        --maxsize N     Maximum size for --hexdb or --deserialized database
        --new           Initialize FILE to an empty database
        --normal        FILE is an ordinary SQLite database
        --nofollow      Do not follow symbolic links
        --readonly      Open FILE readonly
        --zip           FILE is a ZIP archive
.output ?FILE?           Send output to FILE or stdout if FILE is omitted
.parameter CMD ...       Manage SQL parameter bindings
   clear                   Erase all bindings
   init                    Initialize the TEMP table that holds bindings
   list                    List the current parameter bindings
   set PARAMETER VALUE     Given SQL parameter PARAMETER a value of VALUE
                           PARAMETER should start with one of: $ : @ ?
   unset PARAMETER         Remove PARAMETER from the binding table
.print STRING...         Print literal STRING
.progress N              Invoke progress handler after every N opcodes
   --limit N                 Interrupt after N progress callbacks
   --once                    Do no more than one progress interrupt
   --quiet|-q                No output except at interrupts
   --reset                   Reset the count for each input and interrupt
   --timeout S               Halt after running for S seconds
.prompt MAIN CONTINUE    Replace the standard prompts
   --hard-reset              Unset SQLITE_PS1/2 and then --reset
   --no-color                Disable color prompts. Use --color to re-enable
   --reset                   Revert to default prompts
   --show                    Show the current prompt strings
   --                        No more options. Subsequent args are prompts
.quit                    Stop interpreting input stream, exit if primary.
.read FILE               Read input from FILE or command output
    If FILE begins with "|", it is a command that generates the input.
.restore ?DB? FILE       Restore content of DB (default "main") from FILE
.save ?OPTIONS? FILE     Write database to FILE (an alias for .backup ...)
.scanstats on|off|est    Turn sqlite3_stmt_scanstatus() metrics on or off
.schema ?PATTERN?        Show the CREATE statements matching PATTERN
   Options:
      --indent             Try to pretty-print the schema
      --nosys              Omit objects whose names start with "sqlite_"
,selftest ?OPTIONS?      Run tests defined in the SELFTEST table
    Options:
       --init               Create a new SELFTEST table
       -v                   Verbose output
,separator COL ?ROW?     Change the column and row separators
.sha3sum ...             Compute a SHA3 hash of database content
    Options:
      --schema              Also hash the sqlite_schema table
      --sha3-224            Use the sha3-224 algorithm
      --sha3-256            Use the sha3-256 algorithm (default)
      --sha3-384            Use the sha3-384 algorithm
      --sha3-512            Use the sha3-512 algorithm
    Any other argument is a LIKE pattern for tables to hash
.shell CMD ARGS...       Run CMD ARGS... in a system shell
,show                    Show the current values for various settings
.stats ?ARG?             Show stats or turn stats on or off
   off                      Turn off automatic stat display
   on                       Turn on automatic stat display
   stmt                     Show statement stats
   vmstep                   Show the virtual machine step count only
.system CMD ARGS...      Run CMD ARGS... in a system shell
.tables ?TABLE?          List names of tables matching LIKE pattern TABLE
.testcase NAME           Begin a test case.
,testctrl CMD ...        Run various sqlite3_test_control() operations
                           Run ".testctrl" with no arguments for details
.timeout MS              Try opening locked tables for MS milliseconds
.timer on|off|once       Turn SQL timer on or off.
.trace ?OPTIONS?         Output each SQL statement as it is run
    FILE                    Send output to FILE
    stdout                  Send output to stdout
    stderr                  Send output to stderr
    off                     Disable tracing
    --expanded              Expand query parameters
    --plain                 Show SQL as it is input
    --stmt                  Trace statement execution (SQLITE_TRACE_STMT)
    --profile               Profile statements (SQLITE_TRACE_PROFILE)
    --row                   Trace each row (SQLITE_TRACE_ROW)
    --close                 Trace connection close (SQLITE_TRACE_CLOSE)
.version                 Show source, library and compiler versions
.vfsinfo ?AUX?           Information about the top-level VFS
.vfslist                 List all available VFSes
.vfsname ?AUX?           Print the name of the VFS stack
,width NUM1 NUM2 ...     Set minimum column widths for columnar output
     Negative values right-justify
.www                     Display output of the next command in web browser
    --plain                 Show results as text/plain, not as HTML
"#;

/// The usage text of the commands that have one, shown instead of their
/// entry.
const USAGE: [(&str, &str); 7] = [
    (
        ".check",
        r#"USAGE: .check [OPTIONS] PATTERN

Verify results of commands since the most recent .testcase command.
Restore output to the console, unless --keep is used.

If PATTERN starts with "<<ENDMARK" then the actual pattern is taken from
subsequent lines of text up to the first line that begins with ENDMARK.
All pattern lines and the ENDMARK are discarded.

Options:
  --exact                Do an exact comparison including leading and
                         trailing whitespace.
  --glob                 Treat PATTERN as a GLOB
  --keep                 Do not reset the testcase.  More .check commands
                         will follow.
  --notglob              Output should not match PATTERN
  --show                 Write testcase output to the screen, for debugging.
"#,
    ),
    (
        ".import",
        r#"USAGE: .import [OPTIONS] FILE TABLE

Import CSV or similar text from FILE into TABLE.  If TABLE does
not exist, it is created using the first row of FILE as the column
names.  If FILE begins with "|" then it is a command that is run
and the output from the command is used as the input data.  If
FILE begins with "<<" followed by a label, then content is read from
the script until the first line that matches the label.

The content of FILE is interpreted using RFC-4180 ("CSV") quoting
rules unless the current mode is "ascii" or "tabs" or unless one
the --ascii option is used.

The column and row separators must be single ASCII characters.  If
multiple characters or a Unicode character are specified for the
separators, then only the first byte of the separator is used.  Except,
if the row separator is \n and the mode is not --ascii, then \r\n is
understood as a row separator too.

Options:
  --ascii         Do not use RFC-4180 quoting.  Use \037 and \036
                  as column and row separators on input, unless other
                  delimiters are specified using --colsep and/or --rowsep
  --colsep CHAR   Use CHAR as the column separator.
  --csv           Input is standard RFC-4180 CSV.
  --esc CHAR      Use CHAR as an escape character in unquoted CSV inputs.
  --qesc CHAR     Use CHAR as an escape character in quoted CSV inputs.
  --rowsep CHAR   Use CHAR as the row separator.
  --schema S      When creating TABLE, put it in schema S
  --skip N        Ignore the first N rows of input
  -v              Verbose mode
"#,
    ),
    (
        ".mode",
        r#"USAGE: .mode [MODE] [OPTIONS]

Change the output mode to MODE and/or apply OPTIONS to the output mode.
Arguments are processed from left to right.  If no arguments, show the
current output mode and relevant options.  Use the --list option to get
a list of available MODE values.  Use -v to show all the current output
mode settings.

Options:
  --align STRING           Set the alignment of text in columnar modes
                           String consists of characters 'L', 'C', 'R'
                           meaning "left", "centered", and "right", with
                           one letter per column starting from the left.
                           Unspecified alignment defaults to 'L'.
  --blob-quote ARG         ARG can be "auto", "text", "sql", "hex", "tcl",
                           "json", or "size".  Default is "auto".
  --border on|off          Show outer border on "box" and "table" modes.
  --charlimit N            Set the maximum number of output characters to
                           show for any single SQL value to N. Longer values
                           truncated. Zero means "no limit".
  --colsep STRING          Use STRING as the column separator
  --escape ESC             Enable/disable escaping of control characters
                           found in the output. ESC can be "auto", "off",
                           "ascii", or "symbol".  Default is "auto"
  --fpfmt STRING           String is a printf-style format string used to
                           render floating-point values.
  --ifmt STRING            String is a printf-style format string used to
                           render integer values.
  --linelimit N            Set the maximum number of output lines to show for
                           any single SQL value to N. Longer values are
                           truncated. Zero means "no limit". Only works
                           in "line" mode and in columnar modes.
  --limits L,C,T           Shorthand for "--linelimit L --charlimit C
                           --titlelimit T". The ",T" can be omitted in which
                           case the --titlelimit is unchanged.  The argument
                           can also be "off" to mean "0,0,0" or "on" to
                           mean "5,300,20".
  --list                   List available modes
  --multiinsert N          In "insert" mode, put multiple rows on a single
                           INSERT statement until the size exceeds N bytes.
  --null STRING            Render SQL NULL values as the given string
  --once                   Setting changes to the right are reverted after
                           the next SQL command.
  --quote ARG              Enable/disable quoting of text. ARG can be
                           "off", "on", "sql", "relaxed", "csv", "html",
                           "tcl", or "json". "off" means show the text as-is.
                           "on" is an alias for "sql".
  --reset                  Changes all mode settings back to their default.
  --rowcount BOOLEAN       Show "(N rows)" at the end of query results.
  --rowsep STRING          Use STRING as the row separator
  --sw|--screenwidth N     Declare the screen width of the output device
                           to be N characters.  An attempt may be made to
                           wrap output text to fit within this limit. Zero
                           means "no limit".  Or N can be "auto" to set the
                           width automatically.
  --tablename NAME         Set the name of the table for "insert" mode.
  --tag NAME               Save current settings as a new mode called NAME.
  --textjsonb BOOLEAN      If enabled, JSONB text is displayed as text JSON.
  --title ARG              Whether or not to show column headers, and if so
                           how to encode them.  ARG can be "off", "on",
                           "always", "sql", "csv", "html", "tcl", or "json".
  --titlelimit N           Limit the length of column titles to N characters.
  -v|--verbose             Verbose output
  --widths LIST            Set the columns widths for columnar modes. The
                           argument is a list of integers, one for each
                           column. A "0" width means use a dynamic width
                           based on the actual width of data. If there are
                           fewer entries in LIST than columns, "0" is used
                           for the unspecified widths.
  --wordwrap BOOLEAN       Enable/disable word wrapping
  --wrap N                 Wrap columns wider than N characters
  --ww                     Shorthand for "--wordwrap on"
"#,
    ),
    (
        ".once",
        r#"USAGE: .once [OPTIONS] FILE ...

Write the output for the next line of SQL or the next dot-command into
FILE.  If FILE begins with "|" then it is a program into which output
is written. The FILE argument should be omitted if one of the -e, -w,
or -x options is used.

Options:
  -e                Capture output into a temporary file then bring up
                    a text editor on that temporary file.
  --plain           Use plain text rather than HTML tables with -w
  -w                Capture output into an HTML file then bring up that
                    file in a web browser
  -x                Show the output in a spreadsheet.  Output is
                    written to a temp file as CSV then the spreadsheet
                    is launched when
"#,
    ),
    (
        ".output",
        r#"USAGE: .output [OPTIONS] [FILE]

Begin redirecting output to FILE.  Or if FILE is omitted, revert
to sending output to the console.  If FILE begins with "|" then
the remainder of file is taken as a pipe and output is directed
into that pipe.  If FILE is "memory" then output is captured in an
internal memory buffer.  If FILE is "off" then output is redirected
into /dev/null or the equivalent.

Options:
  --bom             Prepend a byte-order mark to the output
  -e                Accumulate output in a temporary text file then
                    launch a text editor when the redirection ends.
  --error-prefix X  Use X as the left-margin prefix for error messages.
                    Set to an empty string to restore the default.
  --keep            Keep redirecting output to its current destination.
                    Use this option in combination with --show or
                    with --error-prefix when you do not want to stop
                    a current redirection.
  --plain           Use plain text rather than HTML tables with -w
  --show            Show output text captured by .testcase or by
                    redirecting to "memory".
  -w                Show the output in a web browser.  Output is
                    written into a temporary HTML file until the
                    redirect ends, then the web browser is launched.
                    Query results  are shown as HTML tables, unless
                    the --plain is used too.
  -x                Show the output in a spreadsheet.  Output is
                    written to a temp file as CSV then the spreadsheet
                    is launched when
"#,
    ),
    (
        ".stats",
        r#"USAGE: .stats [OPTIONS] ...

Show status information about the database and database connection.
The stats setting is persistent, unless the --once option is used.
Options are cumulative and are processed from left to right.
If no options are given, that is the same as ".stats all --once".

Options:
  all          Show all available stats.
  io           Show I/O stats (Linux only).
  mem          Show basic memory usage.
  off          Show nothing.  Turn off stat display.
  on           Shorthand for "stmt xmem".
  --once       Show the stats once. Do not change the default stats display.
  reset        Reset "max" values after next display of each that value.
  stmt         Show information about the last SQL statement.
  vmstep       Show the number of virtual machine steps taken.
  xmem         Show detailed memory status information
  xstmt        Show details about each SQL statement
"#,
    ),
    (
        ".testcase",
        r#"USAGE: .testcase [OPTIONS] NAME

Start a new test case identified by NAME.  All output
through the next ".check" command is captured for comparison. See the
".check" command for additional informatioon.

Options:
  --error-prefix TEXT       Change error message prefix text to TEXT
"#,
    ),
];

/// The entries: each a first line and its detail lines.
fn entries() -> Vec<Vec<&'static str>> {
    let mut out: Vec<Vec<&str>> = Vec::new();
    for l in ENTRIES.lines() {
        if l.starts_with(['.', ',']) || out.is_empty() {
            out.push(vec![l]);
        } else if let Some(e) = out.last_mut() {
            e.push(l);
        }
    }
    out
}

/// `.help [PATTERN]` as the pin answers it: the listed commands' first
/// lines with no pattern (or `-a`, `-all`, `--all`); with `0`, the
/// entries of the unlisted ones; else the listed commands whose first
/// line globs `.PATTERN*` (case-sensitive), with the details (or the
/// usage text) when only one does; else every listed entry with a line
/// LIKE `%PATTERN%`; else `Nothing matches`.
pub fn help(pattern: Option<&str>) -> String {
    let all = entries();
    let mut out = String::new();
    let mut put = |l: &str| {
        out.push_str(l);
        out.push('\n');
    };
    let pat = match pattern {
        None | Some("-a" | "-all" | "--all") => "",
        Some("0") => {
            for e in all.iter().filter(|e| e[0].starts_with(',')) {
                put(&e[0].replacen(',', ".", 1));
                e[1..].iter().for_each(|l| put(l));
            }
            return out;
        }
        Some(p) => p.strip_prefix('.').unwrap_or(p),
    };
    let start = format!(".{pat}*");
    let globs = |s: &str| glob(start.as_bytes(), s.as_bytes());
    let hits: Vec<usize> = (0..all.len()).filter(|i| globs(all[*i][0])).collect();
    if let [i] = hits.as_slice() {
        if let Some((_, text)) = USAGE.iter().find(|u| globs(u.0)) {
            return (*text).to_string();
        }
        // (The pin's loop stops short of its table's last line.)
        let e = &all[*i];
        let last = i + 1 == all.len() && e.len() > 1;
        e[..e.len() - usize::from(last)].iter().for_each(|l| put(l));
        return out;
    }
    if !hits.is_empty() {
        hits.iter().for_each(|i| put(all[*i][0]));
        return out;
    }
    let pat = pattern.unwrap_or("");
    let part = format!("%{pat}%");
    for e in all.iter().filter(|e| e[0].starts_with('.')) {
        if e.iter().any(|l| like(part.as_bytes(), l.as_bytes())) {
            e.iter().for_each(|l| put(l));
        }
    }
    if out.is_empty() {
        out = format!("Nothing matches '{pat}'\n");
    }
    out
}

/// The characters of `b` as SQLite's pattern matcher reads them: a
/// complete UTF-8 sequence as its code point, any other byte as itself.
fn chars(b: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let need = match c {
            0xc0..=0xdf => 1,
            0xe0..=0xef => 2,
            0xf0..=0xf7 => 3,
            _ => 0,
        };
        let tail = b
            .get(i + 1..i + 1 + need)
            .filter(|t| t.iter().all(|x| x & 0xc0 == 0x80));
        match tail {
            Some(t) if need > 0 => {
                let mut cp = u32::from(c) & (0x3f >> need);
                for x in t {
                    cp = (cp << 6) | u32::from(x & 0x3f);
                }
                out.push(cp);
                i += need + 1;
            }
            _ => {
                out.push(u32::from(c));
                i += 1;
            }
        }
    }
    out
}

/// SQLite's GLOB (`*`, `?`, `[...]` with ranges and `^`), case
/// sensitive, one character a UTF-8 sequence.
pub fn glob(p: &[u8], s: &[u8]) -> bool {
    glob_cp(&chars(p), &chars(s))
}

fn glob_cp(p: &[u32], s: &[u32]) -> bool {
    const STAR: u32 = b'*' as u32;
    const ANY: u32 = b'?' as u32;
    const OPEN: u32 = b'[' as u32;
    const CLOSE: u32 = b']' as u32;
    match p.first() {
        None => s.is_empty(),
        Some(&STAR) => (0..=s.len()).any(|i| glob_cp(&p[1..], &s[i..])),
        Some(&ANY) => !s.is_empty() && glob_cp(&p[1..], &s[1..]),
        Some(&OPEN) => {
            let Some(&c) = s.first() else {
                return false;
            };
            let mut i = 1;
            let neg = p.get(i) == Some(&u32::from(b'^'));
            if neg {
                i += 1;
            }
            let mut hit = false;
            let mut first = true;
            while i < p.len() && (first || p[i] != CLOSE) {
                first = false;
                if p.get(i + 1) == Some(&u32::from(b'-'))
                    && p.get(i + 2).is_some_and(|e| *e != CLOSE)
                {
                    if p[i] <= c && c <= p[i + 2] {
                        hit = true;
                    }
                    i += 3;
                } else {
                    if p[i] == c {
                        hit = true;
                    }
                    i += 1;
                }
            }
            if i >= p.len() {
                return false;
            }
            hit != neg && glob_cp(&p[i + 1..], &s[1..])
        }
        Some(&c) => s.first() == Some(&c) && glob_cp(&p[1..], &s[1..]),
    }
}

/// SQLite's LIKE (`%`, `_`), ASCII case-insensitive, no escape.
pub fn like(p: &[u8], s: &[u8]) -> bool {
    like_esc(p, s, None)
}

/// SQLite's LIKE with an `ESCAPE` character: `%` any run, `_` one
/// character (a UTF-8 sequence), ASCII letters matching either case,
/// the escape character making the next one literal (a pattern that
/// ends on it matches nothing).
pub fn like_esc(p: &[u8], s: &[u8], esc: Option<u8>) -> bool {
    like_cp(&chars(p), &chars(s), esc.map(u32::from))
}

fn like_cp(p: &[u32], s: &[u32], esc: Option<u32>) -> bool {
    let fold = |c: u32| {
        if (u32::from(b'A')..=u32::from(b'Z')).contains(&c) {
            c + 32
        } else {
            c
        }
    };
    let same = |a: u32, b: Option<&u32>| b.is_some_and(|&b| fold(a) == fold(b));
    match p.first() {
        None => s.is_empty(),
        Some(&c) if Some(c) == esc => match p.get(1) {
            None => false,
            Some(&l) => same(l, s.first()) && like_cp(&p[2..], &s[1..], esc),
        },
        Some(&c) if c == u32::from(b'%') => (0..=s.len()).any(|i| like_cp(&p[1..], &s[i..], esc)),
        Some(&c) if c == u32::from(b'_') => !s.is_empty() && like_cp(&p[1..], &s[1..], esc),
        Some(&c) => same(c, s.first()) && like_cp(&p[1..], &s[1..], esc),
    }
}
