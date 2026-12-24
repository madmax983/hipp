//! The dot-commands that open, copy and switch between databases:
//! `.open`, `.connection`, `.backup`, `.restore`, `.clone` and
//! `.dbtotxt` (SQLite 3.54.1's `shell.c`; v0.17, #65).

use std::io::Write;
use std::path::Path;

use crate::args::{ArgError, Args, Fault, fail, integer_value, option_name};
use crate::db::{self, Db, DbError, Options};
use crate::err;
use crate::render::Val;
use crate::shell::{Shell, not_a_database};

/// Rows copied by `.clone` between two turns of its progress mark.
const SPIN_RATE: usize = 10_000;

/// Where a database's pages come from when it is opened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum From {
    #[default]
    File,
    /// `--hexdb`: a hex dump, in the file or the lines that follow.
    HexDump,
}

/// How the shell opens databases: `.open`'s options, or the command
/// line's.
#[derive(Debug, Clone, Default)]
pub struct Opening {
    pub how: Options,
    pub from: From,
    /// The dump's bytes, once read.
    image: Option<Vec<u8>>,
    /// `-maxsize`: the most bytes a `--deserialize` database grows to.
    pub max_size: i64,
}

impl Shell {
    /// The database, opened now if no input has needed it yet.
    pub fn db(&mut self) -> Result<&mut Db, String> {
        if self.slots[self.active].db.is_none() {
            let db = self.open_now()?;
            self.slots[self.active].db = Some(db);
        }
        self.opened().ok_or_else(String::new)
    }

    fn open_now(&mut self) -> Result<Db, String> {
        let path = self.path().map(str::to_string);
        let mut db = if self.opening.from == From::HexDump {
            // (Read once: a dump of what is no database fails each
            // command that needs it.)
            let image = match self.opening.image.take() {
                Some(image) => image,
                None => self.hex_dump(path.as_deref()).unwrap_or_default(),
            };
            self.opening.image = Some(image.clone());
            db::from_image(image)?
        } else {
            let path = path.unwrap_or_default();
            db::open(&home_path(&path), self.opening.how).map_err(|e| {
                if e == db::CANNOT_OPEN || e.contains("access mode") {
                    format!("unable to open database \"{path}\": {e}")
                } else {
                    e
                }
            })?
        };
        if self.opening.how.in_memory && self.opening.max_size > 0 {
            let size = db.int("PRAGMA page_size", &[]).max(1);
            let pages = (self.opening.max_size / size).max(1);
            let _ = db.exec(&format!("PRAGMA max_page_count = {pages}"));
        }
        Ok(db)
    }

    /// The database a hex dump describes (`readHexDb`): `| size N
    /// pagesize N`, then `| page N offset N` before each page's `|
    /// OFFSET: XX XX ...` lines, up to `| end `. `None`, with a message,
    /// for one that starts otherwise.
    fn hex_dump(&mut self, path: Option<&str>) -> Option<Vec<u8>> {
        let mut file = match path {
            Some(p) => match crate::shell::source(p) {
                Some(s) if !p.starts_with('|') => Some(s),
                _ => {
                    err!("cannot open \"{p}\" for reading");
                    return None;
                }
            },
            None => None,
        };
        let mut n = if file.is_some() { 0 } else { self.line };
        let mut next = || {
            n += 1;
            let from = file.as_mut().or(self.input.as_mut())?;
            from.raw_line()
                .map(|l| String::from_utf8_lossy(&l).into_owned())
        };
        let image = match next().and_then(|l| size_line(&l)) {
            Some((size, page)) => {
                if !(512..=65536).contains(&page) || !page.is_power_of_two() {
                    err!("invalid pagesize");
                    None
                } else {
                    Some(vec![0; size.next_multiple_of(page)])
                }
            }
            None => None,
        };
        let failed = image.is_none();
        let mut image = image.unwrap_or_default();
        let mut offset = 0;
        // (A bad dump in the input is read to its end too, so that its
        // lines do not run as SQL.)
        while !(failed && path.is_some())
            && let Some(l) = next()
            && !l.starts_with("| end ")
        {
            if let Some(o) = page_line(&l) {
                offset = o;
            } else if let Some((at, bytes)) = data_line(&l)
                && let Some(to) = offset
                    .checked_add(at)
                    .and_then(|i: usize| image.get_mut(i..i.checked_add(16)?))
            {
                to.copy_from_slice(&bytes);
            }
        }
        if path.is_none() {
            self.line = n;
        }
        if failed {
            err!("Error on line {n} of --hexdb input");
            return None;
        }
        Some(image)
    }

    /// `.open ?OPTIONS? ?FILE?`: close the database (a WAL-mode log
    /// checkpointed and removed), open the new one at once; one in
    /// memory if that fails.
    pub fn open(&mut self, args: &Args) -> Result<(), Fault> {
        let mut opening = Opening::default();
        let mut new = false;
        let mut file: Option<&str> = None;
        let mut i = 1;
        while let Some(z) = args.get(i) {
            i += 1;
            match option_name(z) {
                Some("new") => new = true,
                Some("readonly") => opening.how.read_only = true,
                // (`sqlite3_open_v2` ignores the flag it sets.)
                Some("exclusive") => {}
                Some("ifexists") => opening.how.existing = true,
                Some("nofollow") => opening.how.no_follow = true,
                Some("deserialize") => opening.how.in_memory = true,
                Some("hexdb") => opening.from = From::HexDump,
                Some("normal") => {
                    opening.how.in_memory = false;
                    opening.from = From::File;
                }
                // (The pin drops the size before it opens the file.)
                Some("maxsize") if args.get(i).is_some() => {
                    integer_value(args.get(i).unwrap_or(""));
                    i += 1;
                }
                Some("append") => {
                    return fail("Error: .open --append is not supported by hipp");
                }
                Some(_) => return fail(format_args!("unknown option: {z}")),
                None if file.is_some() => {
                    return fail(format_args!("extra argument: \"{z}\""));
                }
                None => file = Some(z),
            }
        }
        let slot = &mut self.slots[self.active];
        if let Some(Err(e)) = slot.db.take().map(Db::close) {
            err!("Error: {e}");
        }
        self.io.trace.closed(&mut self.io.out);
        slot.path = file.map(str::to_string);
        slot.limits = crate::Limits::default();
        self.opening = opening;
        if new && let Some(f) = file {
            let f = db::uri(f).map_or_else(|_| f.to_string(), |u| u.path);
            let _ = std::fs::remove_file(f);
        }
        match self.db() {
            Ok(_) => {}
            // (The pin's `.open` reads no page: the file's error comes
            // with the first command that does, as at start-up.)
            Err(e) if not_a_database(&e) => {}
            Err(e) => {
                err!("Error: {e}");
                err!(
                    "Notice: using substitute in-memory database instead of \"{}\"",
                    file.unwrap_or("")
                );
                self.slots[self.active].db = db::from_image(Vec::new()).ok();
            }
        }
        Ok(())
    }

    /// `.connection`, `.connection N`, `.connection close N`.
    pub fn connection(&mut self, args: &Args) -> Result<(), Fault> {
        let number = |i: usize| match args.get(i).map(str::as_bytes) {
            Some([d @ b'0'..=b'9']) => Some(usize::from(d - b'0')),
            _ => None,
        };
        match (args.len(), args.get(1), number(1), number(2)) {
            (1, ..) => {
                for (i, s) in self.slots.iter().enumerate() {
                    let name = match s.path.as_deref() {
                        None => "(memory)",
                        Some("") => "(temporary-file)",
                        Some(p) => p,
                    };
                    let mark = if i == self.active {
                        "ACTIVE"
                    } else if s.db.is_some() {
                        "      "
                    } else {
                        continue;
                    };
                    self.io.out.console(&format!("{mark} {i}: {name}\n"));
                }
            }
            (2, _, Some(i), _) => {
                if i < self.slots.len() {
                    self.active = i;
                }
            }
            (3, Some("close"), _, Some(i)) => {
                if i == self.active {
                    return fail("cannot close the active database connection");
                }
                if let Some(s) = self.slots.get_mut(i)
                    && let Some(Err(e)) = s.db.take().map(Db::close)
                {
                    err!("Error: {e}");
                }
            }
            _ => return fail("Usage: .connection [close] [CONNECTION-NUMBER]"),
        }
        Ok(())
    }

    /// `.backup ?DB? FILE` (`.save`): copy a database into a file.
    pub fn backup(&mut self, args: &Args) -> Result<(), Fault> {
        let mut names: Vec<&str> = Vec::new();
        for (i, z) in args.words().iter().enumerate().skip(1) {
            match option_name(z) {
                Some("append") => {
                    return fail("Error: .backup --append is not supported by hipp");
                }
                // (It only says how the copy is synced.)
                Some("async") => {}
                Some(_) => {
                    let detail = "should be -append or -async";
                    return Err(ArgError::with(i, "unknown option", detail).into());
                }
                None if names.len() == 2 => {
                    return fail("Usage: .backup ?DB? ?OPTIONS? FILENAME");
                }
                None => names.push(z),
            }
        }
        let (schema, file) = match names[..] {
            [] => return fail("missing FILENAME argument on .backup"),
            [file] => ("main", file),
            [schema, file, ..] => (schema, file),
        };
        let mut to = open_other(file)?;
        let image = self.need_db()?.image(schema);
        let done = image.and_then(|image| to.restore("main", &image));
        finish_copy(done, to.close())
    }

    /// `.restore ?DB? FILE`: replace a database by a file's.
    pub fn restore(&mut self, args: &Args) -> Result<(), Fault> {
        let (schema, file) = match args.words() {
            [_, file] => ("main", file),
            [_, schema, file] => (schema.as_str(), file),
            _ => return fail("Usage: .restore ?DB? FILE"),
        };
        let mut from = open_other(file)?;
        let to = self.need_db()?;
        let done = from
            .image("main")
            .and_then(|image| to.restore(schema, &image));
        finish_copy(done, from.close())
    }

    /// `.clone FILE`: a new database made from this one's schema and
    /// rows; what cannot be copied is reported and left out.
    pub fn clone_to(&mut self, args: &Args) -> Result<(), Fault> {
        let (2, Some(file)) = (args.len(), args.get(1)) else {
            return fail("Usage: .clone FILENAME");
        };
        if Path::new(file).exists() {
            err!("File \"{file}\" already exists.");
            return Ok(());
        }
        self.need_db()?;
        let mut to = match db::open(file, Options::default()) {
            Ok(d) => d,
            Err(e) => {
                err!("Cannot create output database: {e}");
                return Ok(());
            }
        };
        let _ = to.exec("BEGIN EXCLUSIVE");
        for tables in [true, false] {
            self.clone_schema(&mut to, tables)?;
        }
        let _ = to.exec("COMMIT");
        if let Err(e) = to.close() {
            err!("Error: {e}");
        }
        Ok(())
    }

    /// Copy the tables with their rows, or everything else.
    fn clone_schema(&mut self, to: &mut Db, tables: bool) -> Result<(), Fault> {
        let is = if tables { "=" } else { "!=" };
        let query =
            format!("SELECT name, sql FROM sqlite_schema WHERE type{is}'table' ORDER BY rowid ASC");
        let rows = match self.need_db()?.rows(&query, &[]) {
            Ok(r) => r,
            Err(e) => {
                err!("Error: ({}) {} on [{query}]", e.code, e.message);
                return Ok(());
            }
        };
        for row in rows {
            let (Some(name), Some(sql)) = (text(row.first()), text(row.get(1))) else {
                continue;
            };
            let sequence = name.eq_ignore_ascii_case("sqlite_sequence");
            if !sequence {
                self.io.out.console(&format!("{name}... "));
                if let Err(e) = to.exec(&sql) {
                    err!("Error: {}\nSQL: [{sql}]", e.message);
                }
            }
            if tables {
                self.clone_rows(to, &name)?;
            }
            self.io.out.console("done\n");
        }
        Ok(())
    }

    fn clone_rows(&mut self, to: &mut Db, table: &str) -> Result<(), Fault> {
        let query = format!("SELECT * FROM {}", db::quoted(table));
        let mut insert = String::new();
        let mut batch: Vec<Vec<Val>> = Vec::new();
        let mut count = 0;
        let mut prepared = true;
        let mut marks: Vec<char> = Vec::new();
        let mut copy = |batch: &mut Vec<Vec<Val>>, insert: &str| {
            let mut rows = batch.drain(..);
            let done = to.for_rows(insert, &mut || rows.next(), &mut |e| {
                err!("Error {}: {}", e.code, e.message);
                true
            });
            if let Err(e) = done {
                err!("Error {}: {} on [{insert}]", e.code, e.message);
                return false;
            }
            true
        };
        let from = self.need_db()?;
        let done = from.each(&query, &[], &mut |mut row| {
            if insert.is_empty() {
                let marks = vec!["?"; row.len()].join(",");
                insert = format!("INSERT OR IGNORE INTO \"{table}\" VALUES({marks});");
            }
            for v in &mut row {
                // (A text goes over as a C string, up to a NUL.)
                if let Val::Text(t) = v
                    && let Some(nul) = t.iter().position(|c| *c == 0)
                {
                    t.truncate(nul);
                }
            }
            batch.push(row);
            count += 1;
            if count % SPIN_RATE == 0 {
                marks.push(['|', '/', '-', '\\'][(count / SPIN_RATE) % 4]);
                prepared = copy(&mut batch, &insert);
            }
            prepared
        });
        if prepared && !batch.is_empty() {
            copy(&mut batch, &insert);
        }
        if let Err(e) = done {
            err!("Error {}: {} on [{query}]", e.code, e.message);
        }
        for m in marks {
            self.io.out.uncaptured(format!("{m}\x08").as_bytes());
        }
        Ok(())
    }

    /// `.dbtotxt`: the database as a hex dump that `.open --hexdb`
    /// reads.
    pub fn dbtotxt(&mut self) -> Result<(), Fault> {
        let shown = |c: u8| match c {
            b'{' | b'}' | b'"' | b'\\' => '.',
            b' '..=b'~' => char::from(c),
            _ => '.',
        };
        let path = self.path().unwrap_or("").to_string();
        let db = self.need_db()?;
        let page = usize::try_from(db.int("PRAGMA page_size", &[])).unwrap_or(0);
        let image = match db.image("main") {
            Ok(i) => i,
            Err(e) => return fail(format_args!("Error: {}", e.message)),
        };
        if page == 0 || image.is_empty() {
            return fail("ERROR: not an error");
        }
        let name = match Path::new(&path).file_name() {
            Some(n) if path != ":memory:" => n.to_string_lossy().into_owned(),
            _ => "unk.db".to_string(),
        };
        let out = &mut self.io.out;
        let _ = writeln!(
            out,
            "| size {} pagesize {page} filename {name}",
            image.len()
        );
        for (p, data) in image.chunks(page).enumerate() {
            let lines = data.chunks(16).enumerate();
            let mut labelled = false;
            for (i, line) in lines.filter(|(_, l)| l.iter().any(|b| *b != 0)) {
                if !labelled {
                    let _ = writeln!(out, "| page {} offset {}", p + 1, p * page);
                    labelled = true;
                }
                let hex: String = line.iter().map(|b| format!(" {b:02x}")).collect();
                let text: String = line.iter().map(|b| shown(*b)).collect();
                let _ = writeln!(out, "|  {:5}:{hex}   {text}", i * 16);
            }
        }
        let _ = writeln!(out, "| end {name}");
        Ok(())
    }
}

fn text(v: Option<&Val>) -> Option<String> {
    match v {
        Some(Val::Text(t)) => Some(String::from_utf8_lossy(t).into_owned()),
        _ => None,
    }
}

/// Open the other database of a copy.
fn open_other(file: &str) -> Result<Db, Fault> {
    db::open(file, Options::default()).or_else(|e| {
        if not_a_database(&e) {
            fail(format_args!("Error: {e}"))
        } else {
            fail(format_args!("Error: cannot open \"{file}\""))
        }
    })
}

fn finish_copy(done: Result<(), DbError>, closed: Result<(), String>) -> Result<(), Fault> {
    if let Err(e) = done {
        return fail(format_args!("Error: {}", e.message));
    }
    if let Err(e) = closed {
        return fail(format_args!("Error: {e}"));
    }
    Ok(())
}

/// Whether an open error says that the database's file cannot be opened,
/// not what is wrong in it.
pub fn no_such_database(e: &str) -> bool {
    e.starts_with("unable to open database \"")
        && (e.ends_with(db::CANNOT_OPEN) || e.contains("\": access mode not allowed: "))
}

/// A path that starts with `~/`, in the home directory unless there is
/// such a file.
fn home_path(path: &str) -> String {
    match (path.strip_prefix('~'), std::env::var("HOME")) {
        (Some(rest), Ok(home))
            if rest.starts_with('/') && !home.is_empty() && !Path::new(path).exists() =>
        {
            format!("{home}{rest}")
        }
        _ => path.to_string(),
    }
}

/// `| size N pagesize N`.
fn size_line(l: &str) -> Option<(usize, usize)> {
    let mut w = l.strip_prefix("| size")?.split_whitespace();
    let size = w.next()?.parse().ok()?;
    let page = w.next().filter(|w| *w == "pagesize").and(w.next())?;
    Some((size, page.parse().ok()?))
}

/// `| page N offset N`, its offset.
fn page_line(l: &str) -> Option<usize> {
    let mut w = l.strip_prefix("| page")?.split_whitespace();
    w.next()?.parse::<usize>().ok()?;
    w.next()
        .filter(|w| *w == "offset")
        .and(w.next())?
        .parse()
        .ok()
}

/// `| OFFSET: XX` with sixteen bytes in hex.
fn data_line(l: &str) -> Option<(usize, [u8; 16])> {
    let (at, rest) = l.strip_prefix('|')?.split_once(':')?;
    let mut w = rest.split_whitespace();
    let mut bytes = [0; 16];
    for b in &mut bytes {
        *b = (u32::from_str_radix(w.next()?, 16).ok()? & 0xff) as u8;
    }
    Some((at.trim().parse().ok()?, bytes))
}
