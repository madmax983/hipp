//! `.import`: rows of a CSV-like or ASCII-separated text put into a
//! table, made from the first row when there is none (`dotCmdImport`,
//! `csv_read_one_field`, `ascii_read_one_field` and `zAutoColumn` of
//! SQLite 3.54.1's `shell.c`; v0.17, #65).

use std::cell::RefCell;
use std::io::Write;
use std::process::{Command, Stdio};

use crate::args::{ArgError, Args, Fault, fail, integer_value, option_name};
use crate::err;
use crate::render::Val;
use crate::shell::Shell;

/// The text being imported, read a field at a time (`ImportCtx`).
struct Reader {
    /// The name its messages give it.
    name: String,
    text: Vec<u8>,
    at: usize,
    line: usize,
    /// Fields end at the separators alone: no quotes, no line ends.
    ascii: bool,
    colsep: u8,
    rowsep: u8,
    /// The escape character in a quoted field, and in any other.
    quoted_esc: Option<u8>,
    esc: Option<u8>,
    /// What ended the last field, `None` for the end of the text.
    end: Option<u8>,
    started: bool,
}

impl Reader {
    fn next(&mut self) -> Option<u8> {
        let c = self.text.get(self.at).copied();
        self.at += usize::from(c.is_some());
        c
    }

    /// The next field, cut at a NUL as the pin's C strings are; `None`
    /// at the end of the text.
    fn field(&mut self) -> Option<Vec<u8>> {
        let mut z = if self.ascii {
            self.ascii_field()?
        } else {
            self.csv_field()?
        };
        if let Some(nul) = z.iter().position(|c| *c == 0) {
            z.truncate(nul);
        }
        Some(z)
    }

    fn ascii_field(&mut self) -> Option<Vec<u8>> {
        self.end = None;
        let mut z = Vec::new();
        let mut c = Some(self.next()?);
        while let Some(b) = c.filter(|b| *b != self.colsep && *b != self.rowsep) {
            z.push(b);
            c = self.next();
        }
        self.line += usize::from(c == Some(self.rowsep));
        self.end = c;
        Some(z)
    }

    fn csv_field(&mut self) -> Option<Vec<u8>> {
        if !self.started && self.text[self.at..].starts_with(b"\xef\xbb\xbf") {
            self.started = true;
            self.at += 3;
        }
        self.end = None;
        let mut c = Some(self.next()?);
        self.started = true;
        if c == Some(b'"') {
            return Some(self.quoted_field());
        }
        let mut z = Vec::new();
        while let Some(b) = c.filter(|b| *b != self.colsep && *b != self.rowsep) {
            // (An escape at the end of the text is kept as the byte C's
            // `EOF` makes.)
            z.push(if self.esc == Some(b) {
                self.next().unwrap_or(0xff)
            } else {
                b
            });
            c = self.next();
        }
        if c == Some(self.rowsep) {
            self.line += 1;
            if z.last() == Some(&b'\r') {
                z.pop();
            }
        }
        self.end = c;
        Some(z)
    }

    /// The rest of a field that started with a `"`.
    fn quoted_field(&mut self) -> Vec<u8> {
        let start = self.line;
        let mut z: Vec<u8> = Vec::new();
        // The byte before, and the one before that.
        let (mut before, mut second) = (0, 0);
        loop {
            let c = self.next();
            let row = c == Some(self.rowsep);
            self.line += usize::from(row);
            if c.is_some() && c == self.quoted_esc {
                z.push(self.next().unwrap_or(0xff));
                (before, second) = (0, 0);
                continue;
            }
            if c == Some(b'"') && before == b'"' {
                before = 0;
                continue;
            }
            let closed = before == b'"';
            if closed && (row || c == Some(self.colsep) || c.is_none())
                || row && before == b'\r' && second == b'"'
            {
                let quote = z.iter().rposition(|c| *c == b'"').unwrap_or(0);
                z.truncate(quote);
                self.end = c;
                return z;
            }
            if closed && c != Some(b'\r') {
                err!("{}:{}: unescaped \" character", self.name, self.line);
            }
            let Some(c) = c else {
                err!("{}:{start}: unterminated \"-quoted field", self.name);
                self.end = None;
                return z;
            };
            z.push(c);
            (second, before) = (before, c);
        }
    }

    /// The rest of a row nobody asked for: how many fields it had.
    fn skip_fields(&mut self) -> usize {
        let mut n = 0;
        while self.end == Some(self.colsep) {
            self.field();
            n += 1;
        }
        n
    }

    /// The next row for a table of `width` columns; `None` at the end.
    /// `start` is set to the row's line.
    fn row(&mut self, width: usize, ascii_mode: bool, start: &mut usize) -> Option<Vec<Val>> {
        while self.end.is_some() {
            *start = self.line;
            let mut vals = Vec::with_capacity(width);
            while vals.len() < width {
                let i = vals.len();
                let z = self.field();
                if i == 0 && (z.is_none() || ascii_mode && z.as_ref().is_some_and(Vec::is_empty)) {
                    break;
                }
                let last = i + 1 == width;
                vals.push(match &z {
                    Some(z) => Val::Text(z.clone()),
                    None if last && !self.ascii => Val::Text(Vec::new()),
                    None => Val::Null,
                });
                if !last && self.end != Some(self.colsep) {
                    if i == 0 && matches!(z.as_deref(), Some(b"\n" | b"\r\n")) {
                        // (The line end after another row separator.)
                        vals.clear();
                        break;
                    }
                    err!(
                        "{}:{start}: expected {width} columns but found {} \
                         - filling the rest with NULL",
                        self.name,
                        i + 1
                    );
                    vals.resize_with(width, || Val::Null);
                }
            }
            if self.end == Some(self.colsep) {
                let found = vals.len() + self.skip_fields();
                err!(
                    "{}:{start}: expected {width} columns but found {found} - extras ignored",
                    self.name
                );
            }
            if vals.len() == width {
                return Some(vals);
            }
        }
        None
    }
}

/// `.import`'s words.
struct Options<'a> {
    file: &'a str,
    table: &'a str,
    schema: Option<&'a str>,
    skip: i64,
    verbose: u32,
    /// `--csv` or `--ascii`: whether the latter.
    ascii: Option<bool>,
    colsep: Option<u8>,
    rowsep: Option<u8>,
    quoted_esc: Option<u8>,
    esc: Option<u8>,
}

fn options(args: &Args) -> Result<Options<'_>, ArgError> {
    let mut o = Options {
        file: "",
        table: "",
        schema: None,
        skip: 0,
        verbose: 0,
        ascii: None,
        colsep: None,
        rowsep: None,
        quoted_esc: None,
        esc: None,
    };
    let (mut file, mut table) = (None, None);
    let mut i = 1;
    while let Some(z) = args.get(i) {
        let at = i;
        i += 1;
        let Some(name) = option_name(z) else {
            if file.is_none() {
                file = Some(z);
            } else if table.is_none() {
                table = Some(z);
            } else {
                return Err(ArgError::new(at, "unknown argument"));
            }
            continue;
        };
        match name {
            "v" => o.verbose += 1,
            "ascii" => {
                o.colsep = o.colsep.or(Some(0x1f));
                o.rowsep = o.rowsep.or(Some(0x1e));
                o.ascii = Some(true);
            }
            "csv" => {
                o.colsep = o.colsep.or(Some(b','));
                o.rowsep = o.rowsep.or(Some(b'\n'));
                o.ascii = Some(false);
            }
            "schema" | "skip" | "esc" | "qesc" | "colsep" | "rowsep" => {
                let Some(value) = args.get(i) else {
                    return Err(ArgError::missing(at));
                };
                let byte = args.bytes(i).first().copied();
                i += 1;
                match name {
                    "schema" => o.schema = Some(value),
                    "skip" => o.skip = integer_value(value),
                    "esc" => o.esc = byte,
                    "qesc" => o.quoted_esc = byte,
                    "colsep" => o.colsep = byte,
                    _ => o.rowsep = byte,
                }
            }
            _ => return Err(ArgError::new(at, "unknown option")),
        }
    }
    let Some(t) = table else {
        let what = if file.is_none() { "FILE" } else { "TABLE" };
        return Err(ArgError::with(
            args.len(),
            "",
            format!("Missing {what} argument\n"),
        ));
    };
    o.file = file.unwrap_or("");
    o.table = t;
    Ok(o)
}

impl Shell {
    pub fn import(&mut self, args: &Args) -> Result<(), Fault> {
        let o = options(args)?;
        self.need_db()?;
        let ascii_mode = self.io.modes.now.is("ascii");
        let ascii = o.ascii.unwrap_or(ascii_mode);
        let spec = &self.io.modes.now.spec;
        let first = |s: &Option<Vec<u8>>| s.as_ref().and_then(|s| s.first().copied());
        let colsep = o.colsep.or(first(&spec.colsep)).unwrap_or(b',');
        if !colsep.is_ascii() {
            return fail("Error: .import column separator must be ASCII");
        }
        let mut rowsep = o.rowsep.or(first(&spec.rowsep)).unwrap_or(b'\n');
        if rowsep == b'\r' && !ascii {
            rowsep = b'\n';
        }
        if !rowsep.is_ascii() {
            return fail("Error: .import row separator must be ASCII");
        }
        let before = self.line;
        let (name, text, line) = self.import_text(o.file)?;
        // The lines of the input before a `<<MARK` text.
        let offset = line - 1;
        let mut from = Reader {
            name,
            text,
            at: 0,
            line,
            ascii,
            colsep,
            rowsep,
            quoted_esc: o.quoted_esc,
            esc: o.esc,
            end: Some(rowsep),
            started: false,
        };
        debug_assert!(offset == 0 || offset == before);
        if o.verbose >= 1 {
            let shown = |c| String::from_utf8_lossy(&crate::render::c_string(&[c])).into_owned();
            let _ = writeln!(
                self.io.out,
                "Column separator {}, row separator {}",
                shown(colsep),
                shown(rowsep)
            );
        }
        for _ in 0..o.skip {
            if from.field().is_none() {
                break;
            }
            from.skip_fields();
        }
        let (sql, width) = self.import_table(&o, &mut from)?;
        if width == 0 {
            return Ok(());
        }
        let bail = self.bail;
        let db = self.need_db()?;
        let own = !db.in_transaction();
        let state = RefCell::new((&mut from, 0usize, 0usize));
        if own {
            let _ = db.exec("BEGIN");
        }
        let mut errors = 0usize;
        let done = db.for_rows(
            &sql,
            &mut || {
                let (from, start, rows) = &mut *state.borrow_mut();
                let row = from.row(width, ascii_mode, start);
                *rows += usize::from(row.is_some());
                row
            },
            &mut |e| {
                let s = state.borrow();
                err!("{}:{}: INSERT failed: {}", s.0.name, s.1, e.message);
                errors += 1;
                !bail
            },
        );
        if own {
            let _ = db.exec("COMMIT");
        }
        if let Err(e) = done {
            return fail(format_args!("Error: {}", e.message));
        }
        let rows = state.into_inner().2;
        if o.verbose > 0 {
            let _ = writeln!(
                self.io.out,
                "Added {} rows with {errors} errors using {} lines of input",
                rows - errors,
                from.line - 1 - offset
            );
        }
        if errors > 0 {
            return Err(Fault::Said);
        }
        Ok(())
    }

    /// The text to import: its name for messages, the bytes, and the
    /// number of its first line.
    fn import_text(&mut self, file: &str) -> Result<(String, Vec<u8>, usize), Fault> {
        if let Some(mark) = file.strip_prefix("<<").filter(|m| !m.is_empty()) {
            let start = self.line;
            let (text, found) = self.here_text(mark);
            if !found {
                let after = std::mem::replace(&mut self.line, start);
                let loc = self.location();
                self.line = after;
                return fail(format_args!(
                    "{loc} Content terminator \"{mark}\" not found."
                ));
            }
            let name = self.source.as_deref().unwrap_or("<stdin>");
            return Ok((name.to_string(), text, start + 1));
        }
        let (name, text) = if let Some(cmd) = file.strip_prefix('|') {
            let _ = self.io.out.flush();
            let out = Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .stderr(Stdio::inherit())
                .output();
            ("<pipe>", out.map(|o| o.stdout))
        } else {
            (file, std::fs::read(file))
        };
        match text {
            Ok(text) => Ok((name.to_string(), text, 1)),
            Err(_) => Err(ArgError::with(usize::MAX, "", format!("cannot open \"{file}\"")).into()),
        }
    }

    /// The lines of the input up to one that starts with `mark`, and
    /// whether there is one.
    pub fn here_text(&mut self, mark: &str) -> (Vec<u8>, bool) {
        let mut text = Vec::new();
        while let Some(line) = self.input.as_mut().and_then(|i| i.raw_line()) {
            self.line += usize::from(line.ends_with(b"\n"));
            if line.starts_with(mark.as_bytes()) {
                return (text, true);
            }
            text.extend_from_slice(&line);
        }
        (text, false)
    }

    /// The INSERT for the table, made now from the text's first row if
    /// there is none, and its number of columns.
    fn import_table(
        &mut self,
        o: &Options<'_>,
        from: &mut Reader,
    ) -> Result<(String, usize), Fault> {
        let quoted = crate::db::quoted;
        let columns = match o.schema {
            Some(_) => "SELECT count(*) FROM pragma_table_info(?1, ?2)",
            None => "SELECT count(*) FROM pragma_table_info(?1)",
        };
        let mut names = vec![crate::db::text(o.table)];
        names.extend(o.schema.map(crate::db::text));
        let mut width = self.need_db()?.int(columns, &names);
        if width == 0 {
            let mut row: Vec<Vec<u8>> = Vec::new();
            while let Some(name) = from.field() {
                row.push(name);
                if from.end != Some(from.colsep) {
                    break;
                }
            }
            if row.is_empty() {
                return fail(format_args!("{}: empty file", from.name));
            }
            let (columns_text, renamed) = auto_columns(&row);
            if !renamed.is_empty() {
                err!(
                    "Columns renamed during .import {} due to duplicates:\n{renamed}",
                    from.name
                );
            }
            let sql = format!(
                "CREATE TABLE {}.{}{columns_text}\n",
                quoted(o.schema.unwrap_or("main")),
                quoted(o.table)
            );
            if o.verbose >= 1 {
                let _ = writeln!(self.io.out, "{sql}");
            }
            let db = self.need_db()?;
            if let Err(e) = db.exec(&sql) {
                return fail(format_args!("{sql} failed:\n{}", e.message));
            }
            width = db.int(columns, &names);
        }
        let width = usize::try_from(width).unwrap_or(0);
        let schema = o.schema.map(|s| quoted(s) + ".").unwrap_or_default();
        let marks = vec!["?"; width].join(",");
        let sql = format!("INSERT INTO {schema}{} VALUES({marks})", quoted(o.table));
        if o.verbose >= 2 && width > 0 {
            let _ = writeln!(self.io.out, "Insert using: {sql}");
        }
        Ok((sql, width))
    }
}

/// The column list for a new table from its first row, and the names
/// changed to make each its own (`zAutoColumn`): a name another column
/// has too gets `_` and its position, with as many zeros before it as
/// keep that name free.
fn auto_columns(row: &[Vec<u8>]) -> (String, String) {
    let names: Vec<String> = row
        .iter()
        .map(|n| match n.as_slice() {
            [] => "?".to_string(),
            n => String::from_utf8_lossy(n).into_owned(),
        })
        .collect();
    let count = |all: &[String]| {
        let mut n = std::collections::HashMap::<String, usize>::new();
        for name in all {
            *n.entry(name.to_ascii_lowercase()).or_default() += 1;
        }
        n
    };
    let counts = count(&names);
    let repeated = |n: &String| counts.get(&n.to_ascii_lowercase()).is_some_and(|c| *c > 1);
    let mut digits = 0;
    while 10f64.powi(digits) < names.len() as f64 + 0.5 {
        digits += 1;
    }
    let digits = usize::try_from(digits).unwrap_or(1);
    // (The zeros are counted with the position padded to `digits`, but
    // the names are then made without that padding, as on the pin.)
    let renamed = |zeros: usize, pad: usize| -> Vec<String> {
        let zeros = "0".repeat(zeros);
        let each = names.iter().enumerate();
        each.map(|(i, n)| {
            if repeated(n) {
                format!("{n}_{zeros}{:0pad$}", i + 1)
            } else {
                n.clone()
            }
        })
        .collect()
    };
    let zeros = (0..)
        .find(|z| count(&renamed(*z, digits)).values().all(|c| *c == 1))
        .unwrap_or(0);
    let new = renamed(zeros, 1);
    let quoted = crate::db::quoted;
    let mut columns = "(\n".to_string();
    for (i, n) in new.iter().enumerate() {
        if i > 0 {
            columns.push_str(if i % 4 > 0 { ", " } else { ",\n " });
        }
        columns.push_str(&quoted(n));
    }
    columns.push(')');
    let changes: Vec<String> = names
        .iter()
        .zip(&new)
        .filter(|(a, b)| a != b)
        .map(|(a, b)| format!("{} to {}", quoted(a), quoted(b)))
        .collect();
    (columns, changes.join(",\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(row: &[&str]) -> (String, String) {
        let row: Vec<Vec<u8>> = row.iter().map(|n| n.as_bytes().to_vec()).collect();
        auto_columns(&row)
    }

    #[test]
    fn distinct_names_are_kept_four_to_a_line() {
        let (columns, renamed) = names(&["a", "b c", "", "d\"", "e"]);
        assert_eq!(columns, "(\n\"a\", \"b c\", \"?\", \"d\"\"\",\n \"e\")");
        assert_eq!(renamed, "");
    }

    #[test]
    fn repeated_names_get_their_position() {
        let (columns, renamed) = names(&["a", "A", "b"]);
        assert_eq!(columns, "(\n\"a_1\", \"A_2\", \"b\")");
        assert_eq!(renamed, "\"a\" to \"a_1\",\n\"A\" to \"A_2\"");
    }

    #[test]
    fn a_taken_name_moves_the_new_ones_on() {
        let (columns, _) = names(&["a", "a", "a_2"]);
        assert_eq!(columns, "(\n\"a_01\", \"a_02\", \"a_2\")");
    }
}
