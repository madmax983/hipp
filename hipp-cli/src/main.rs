//! hipp-cli: a shell over the hipp library (SPEC §9.4, decision
//! D4). Interactive + one-shot modes over the library's SQL
//! subset, output byte-diffable against the pinned SQLite oracle
//! CLI (3.54.1).
//!
//! Its first job is differential testing; demo surface second.
//! The command line is the pin shell's (`options`), its dot-commands,
//! prefixes and messages too (`shell`, with `files`, `import`,
//! `output`, `testcase`, `trace`, `sha3` and `prompt` behind it), and
//! its output modes (`mode`, `render`). What hipp has nothing behind
//! (`.expert`, `.load`, `-vfs`, ...) is refused by name; the list is
//! in `hipp-cli/README.md`. No line editing. The database is
//! `:memory:` when none is named, and opened only when the input first
//! needs it.
//!
//! Bound parameters (v0.16) work as in the oracle shell: every
//! parameter of a statement is bound from the `.parameter set`
//! table by its name (a nameless `?` by `?N`), NULL when the
//! table has no such key.

mod args;
mod db;
mod files;
mod help;
mod import;
mod lazy;
mod mode;
mod options;
mod output;
mod prompt;
mod render;
mod scan;
mod sha3;
mod shell;
mod store;
mod term;
mod testcase;
mod trace;

use std::io::Write;
use std::process::ExitCode;

use args::{ArgError, Args, Fault, fail, integer_value, option_name};
use hipp::{Config, Connection, OwnedValue, SchemaKind, Step, Value};

/// The `.parameter` bindings (v0.16): the oracle shell's
/// `temp.sqlite_parameters` table — key (the parameter's name as
/// written, `?N` for a nameless `?`) to value, in key order.
pub type Params = std::collections::BTreeMap<String, OwnedValue>;

/// The CLI's engine configuration: the defaults (under `std` they
/// include the system clock and, with `datetime`, the process's
/// time zone as `TZ` names it, so `'now'` and `'localtime'` read
/// what the pin's shell reads), the pin's nesting limit for views
/// and CTEs (999 levels read, 1000 are "nested too deep") and its
/// expression and parser depth
/// limits (1000, 2500), which `main`'s thread has the stack for,
/// with a statement arena big enough to expand them (the default
/// 64 KiB holds about 800 nested views, or 2500 tokens), and a seed
/// from the system's entropy (`random()` gave every run the same
/// values).
fn cli_config() -> Config {
    use std::hash::{BuildHasher, Hasher};
    let seed = std::hash::RandomState::new().build_hasher().finish();
    let d = Config::default();
    let (init, max) = (d.stmt_init, d.stmt_max.max(4 * 1024 * 1024));
    d.nonce_seed(seed)
        .max_nesting(1000)
        .max_trigger_depth(1000)
        .depth_limits(
            hipp::sql::parser::PIN_EXPR_DEPTH,
            hipp::sql::parser::PIN_PARSER_DEPTH,
        )
        .statement_arena(init, max)
}

/// The stack of the thread the CLI runs on: room for
/// `cli_config`'s 1000 nested view / CTE levels in a debug build
/// (each costs the planner and executor tens of KiB), for the
/// pin's depth limits (about 13 MiB in a debug build) and for its
/// 999 nested trigger programs (about 250 MiB in a debug build,
/// 20 MiB in a release one). Only the
/// pages a statement touches are ever committed.
const STACK_BYTES: usize = 512 * 1024 * 1024;

/// A column name as the shell's `.schema` view comment prints it
/// (v0.16, CI against the pin: `/* v(a,"+b",b,Q) */`): bare when
/// it is a plain identifier (an ASCII letter or `_`, then letters,
/// digits, `_`) that is not an SQL keyword, else double-quoted
/// with `"` doubled. The keyword list is SQLite's documented one
/// (147 words, sqlite.org/lang_keywords.html); the keyword case is
/// inferred from the shell's quoting rule, not seen in CI.
/// `CREATE TABLE x` as `CREATE TABLE temp.x` (and likewise for an
/// index or a view): the oracle shell's `.schema` form of a TEMP
/// database object.
fn temp_text(sql: &[u8]) -> Vec<u8> {
    prefixed_text(sql, b"temp")
}

/// `CREATE TABLE x` as `CREATE TABLE <db>.x` (and likewise for an
/// index, a view or a trigger): the oracle shell's `.schema` form of
/// an object of a TEMP (`temp`) or attached database (its name,
/// quoted as `shell_quote_name` quotes).
fn prefixed_text(sql: &[u8], db: &[u8]) -> Vec<u8> {
    for p in [
        &b"CREATE TABLE "[..],
        b"CREATE UNIQUE INDEX ",
        b"CREATE INDEX ",
        b"CREATE VIEW ",
        b"CREATE TRIGGER ",
    ] {
        if sql.starts_with(p) {
            let mut v = p.to_vec();
            v.extend_from_slice(db);
            v.push(b'.');
            v.extend_from_slice(&sql[p.len()..]);
            return v;
        }
    }
    sql.to_vec()
}

/// `.schema` for one database (`temp`: the TEMP database): every
/// object with SQL text that `sel` keeps, in schema (rowid) order, as
/// the oracle shell prints them, each view followed by its `/*
/// name(columns) */` comment.
/// The column names are the view's planned ones (v0.16: views
/// execute); a view that cannot be planned — a missing table, a
/// column list of the wrong length, a cycle — gets no comment, as in
/// the oracle shell.
///
/// `attached`: the attached database at that index (v0.16), printed
/// as the oracle shell prints one — every name prefixed with its
/// database's name, quoted as a column name would be.
async fn print_schema<S: hipp::Storage>(
    db: &mut Connection<S>,
    sel: &SchemaSel<'_>,
    out: &mut Vec<Vec<u8>>,
    temp: bool,
    attached: Option<usize>,
) {
    let att_name = attached.and_then(|i| db.attached_db(i).map(|(n, _)| n.to_vec()));
    let quoted = att_name.as_deref().map(shell_quote_name);
    let att_sql = att_name.as_ref().map(|n| {
        let mut q = String::from("SELECT type, name, tbl_name, sql FROM \"");
        q.push_str(&String::from_utf8_lossy(n).replace('"', "\"\""));
        q.push_str("\".sqlite_schema");
        q
    });
    let sql = if let Some(q) = att_sql.as_deref() {
        q
    } else if temp {
        "SELECT type, name, tbl_name, sql FROM sqlite_temp_schema"
    } else {
        "SELECT type, name, tbl_name, sql FROM main.sqlite_schema"
    };
    // (type, name, tbl_name, sql) per schema row (a NULL text, an
    // automatic index's, as `None`).
    type SchemaRow = (Vec<u8>, Vec<u8>, Vec<u8>, Option<Vec<u8>>);
    let mut rows: Vec<SchemaRow> = Vec::new();
    if let Ok(mut st) = db.prepare(sql).await {
        while let Ok(Step::Row) = st.step().await {
            let col = |i| st.column_bytes(i).map(<[u8]>::to_vec);
            if let (Some(t), Some(n), Some(tb)) = (col(0), col(1), col(2)) {
                rows.push((t, n, tb, col(3)));
            }
        }
    }
    for (ty, name, tbl, sql) in rows.iter() {
        if !sel.keeps(name, tbl) {
            continue;
        }
        let Some(sql) = sql else {
            // (`--indent` formats a NULL text as an empty one: the pin
            // prints a blank line for it.)
            if sel.indent {
                out.push(Vec::new());
            }
            continue;
        };
        let shown = match &quoted {
            Some(q) => prefixed_text(sql, q),
            None if temp => temp_text(sql),
            None => sql.clone(),
        };
        let mut shown = if sel.indent {
            pretty(&shown)
        } else {
            complete_sql(&shown)
        };
        shown.push(b';');
        out.push(shown);
        // A virtual table (v0.16) gets the view comment too: its
        // declared columns, as the oracle shell lists them.
        let vtab = ty.as_slice() == b"table"
            && sql.len() >= 20
            && sql[..20].eq_ignore_ascii_case(b"CREATE VIRTUAL TABLE");
        if ty.as_slice() != b"view" && !vtab {
            continue;
        }
        let cols = if vtab {
            if attached.is_some() || temp {
                continue;
            }
            let q = format!(
                "PRAGMA table_info(\"{}\")",
                String::from_utf8_lossy(name).replace('"', "\"\"")
            );
            let mut cols = Vec::new();
            if let Ok(mut st) = db.prepare(&q).await {
                while let Ok(Step::Row) = st.step().await {
                    cols.push(st.column_bytes(1).unwrap_or_default().to_vec());
                }
            }
            if cols.is_empty() {
                continue;
            }
            Some(cols)
        } else if let Some(i) = attached {
            db.attached_db(i)
                .and_then(|(_, a)| a.view_columns(name))
                .map(|v| v.iter().map(|c| c.as_slice().to_vec()).collect())
        } else if temp {
            db.temp_db()
                .and_then(|t| t.view_columns(name))
                .map(|v| v.iter().map(|c| c.as_slice().to_vec()).collect())
        } else {
            db.view_columns(name)
                .map(|v| v.iter().map(|c| c.as_slice().to_vec()).collect())
        };
        let Some(cols): Option<Vec<Vec<u8>>> = cols else {
            continue;
        };
        let mut body: Vec<u8> = Vec::new();
        if let Some(q) = &quoted {
            body.extend_from_slice(q);
            body.push(b'.');
        } else if temp {
            body.extend_from_slice(b"temp.");
        }
        body.extend_from_slice(&shell_quote_name(name));
        body.push(b'(');
        for (i, c) in cols.iter().enumerate() {
            if i > 0 {
                body.push(b',');
            }
            body.extend_from_slice(&shell_quote_name(c.as_slice()));
        }
        body.push(b')');
        // (A `*/` inside would end the comment: the pin writes `**`.)
        for k in 1..body.len() {
            if body[k - 1] == b'*' && body[k] == b'/' {
                body[k] = b'*';
            }
        }
        if let Some(shown) = out.last_mut() {
            *shown = [shown.as_slice(), b"\n/* ", &body, b" */"].concat();
        }
    }
}

/// What `.schema` shows (v0.17 review fix: the pin's options and
/// pattern; it only matched a name exactly).
pub struct SchemaSel<'a> {
    /// The LIKE pattern (a GLOB one when it holds `*`, `?` or `[`).
    pub pat: Option<&'a str>,
    /// `--nosys`: no object named `sqlite_...`.
    pub nosys: bool,
    /// `--indent`: the pin's pretty layout (`pretty`).
    pub indent: bool,
}

impl SchemaSel<'_> {
    /// Whether the object `name` (on table `tbl`) is shown: the pin's
    /// `lower(tbl_name) LIKE pattern ESCAPE '\'` (GLOB for a glob
    /// pattern) — a pattern holding `.` is matched against the literal
    /// text `%s.%s`, as the 3.54.1 shell's `format('%%s.%%s', ...)`
    /// yields — and `--nosys`'s `name NOT LIKE 'sqlite__%' ESCAPE '_'`.
    pub fn keeps(&self, name: &[u8], tbl: &[u8]) -> bool {
        if self.nosys && help::like_esc(b"sqlite\\_%", name, Some(b'\\')) {
            return false;
        }
        let Some(p) = self.pat else {
            return true;
        };
        let target = if p.contains('.') {
            b"%s.%s".to_vec()
        } else {
            tbl.to_ascii_lowercase()
        };
        if p.contains(['*', '?', '[']) {
            help::glob(p.as_bytes(), &target)
        } else {
            help::like_esc(p.as_bytes(), &target, Some(b'\\'))
        }
    }
}

/// `sql` with what makes it end its statement once `;` follows: the
/// pin's `shell_complete_sql` (nothing, `*/` for an open block
/// comment, a newline after a line comment).
fn complete_sql(sql: &[u8]) -> Vec<u8> {
    for term in [&b""[..], b"*/", b"\n"] {
        let mut t = sql.to_vec();
        t.extend_from_slice(term);
        let mut c = t.clone();
        c.push(b';');
        if split_script(&String::from_utf8_lossy(&c)).1 {
            return t;
        }
    }
    sql.to_vec()
}

/// `--indent`'s last line `t` of the text `whole` (not a view's or
/// trigger's): a text that ends inside a line comment (the collapse
/// joined the comment's line with what followed) gets, as on the pin,
/// `;`, a newline and the `)`s it leaves open outside comments, then
/// `complete_sql`.
fn pretty_end(t: &[u8], whole: &[u8]) -> Vec<u8> {
    let (open, in_comment) = scan_tail(whole);
    if !in_comment {
        return complete_sql(t);
    }
    let mut v = t.to_vec();
    v.extend_from_slice(b";\n");
    v.resize(v.len() + open, b')');
    complete_sql(&v)
}

/// The parentheses `sql` leaves open, outside its strings, quoted
/// names and comments, and whether it ends inside a line comment.
fn scan_tail(sql: &[u8]) -> (usize, bool) {
    let mut depth = 0usize;
    let mut i = 0;
    while i < sql.len() {
        let c = sql[i];
        let close = match c {
            b'\'' | b'"' | b'`' => Some(&[c][..]),
            b'[' => Some(&b"]"[..]),
            b'-' if sql.get(i + 1) == Some(&b'-') => Some(&b"\n"[..]),
            b'/' if sql.get(i + 1) == Some(&b'*') => Some(&b"*/"[..]),
            b'(' => {
                depth += 1;
                None
            }
            b')' => {
                depth = depth.saturating_sub(1);
                None
            }
            _ => None,
        };
        i += 1;
        if let Some(end) = close {
            if c == b'/' || c == b'-' {
                i += 1;
            }
            match sql[i..].windows(end.len()).position(|w| w == end) {
                Some(k) => i += k + end.len(),
                None => return (depth, c == b'-'),
            }
        }
    }
    (depth, false)
}

/// The pin's `.schema --indent` layout of one schema text (its
/// `MODE_Pretty`): a view or trigger as is; else blanks collapsed (none
/// after `(` or before `(` / `)`), and a text of 79 bytes or more
/// broken after the first `(` and each top-level `,` (indented two),
/// its closing `)` on a line of its own, an index's `WHERE` terms one
/// `AND` per line (indented four). Returned without its final `;`.
fn pretty(sql: &[u8]) -> Vec<u8> {
    let starts = |p: &[u8]| sql.len() >= p.len() && sql[..p.len()].eq_ignore_ascii_case(p);
    if starts(b"CREATE VIEW") || starts(b"CREATE TRIG") {
        return complete_sql(sql);
    }
    let is_index = starts(b"CREATE INDEX") || starts(b"CREATE UNIQUE INDEX");
    let sp = |c: u8| c == b' ' || (9..=13).contains(&c);
    let mut z: Vec<u8> = Vec::with_capacity(sql.len());
    for &c in sql.iter().skip_while(|c| sp(**c)) {
        if sp(c) {
            if let Some(l) = z.last_mut()
                && *l == b'\r'
            {
                *l = b'\n';
            }
            if z.last().is_some_and(|&l| sp(l) || l == b'(') {
                continue;
            }
        } else if (c == b'(' || c == b')') && z.last().is_some_and(|&l| sp(l)) {
            z.pop();
        }
        z.push(c);
    }
    while z.last().is_some_and(|&l| sp(l)) {
        z.pop();
    }
    // (Probed on the pin: a collapsed text of 78 bytes is broken, one
    // of 77 is not.)
    if z.len() < 78 {
        return pretty_end(&z, &z);
    }
    // (The pin's second pass: nothing inside a string, quoted name or
    // line comment counts.)
    let word = |i: usize, w: &[u8]| {
        z.len() >= i + w.len()
            && z[i..i + w.len()].eq_ignore_ascii_case(w)
            && !z
                .get(i + w.len())
                .is_some_and(|&d| d.is_ascii_alphanumeric() || d == b'_')
    };
    let ws_to_eol = |from: usize| {
        for k in from..z.len() {
            match z[k] {
                b'\n' => return true,
                c if sp(c) => {}
                b'-' if z.get(k + 1) == Some(&b'-') => return true,
                _ => return false,
            }
        }
        true
    };
    let mut out = Vec::with_capacity(z.len() + 64);
    let mut cur: Vec<u8> = Vec::new();
    let (mut n_paren, mut c_end, mut n_line, mut is_where) = (0i64, 0u8, 0usize, false);
    let mut i = 0;
    while i < z.len() {
        let c = z[i];
        if c_end != 0 {
            if c == c_end {
                c_end = 0;
            }
        } else if c == b'"' || c == b'\'' || c == b'`' {
            c_end = c;
        } else if c == b'[' {
            c_end = b']';
        } else if c == b'-' && z.get(i + 1) == Some(&b'-') {
            c_end = b'\n';
        } else if c == b'(' {
            n_paren += 1;
        } else if c == b')' {
            n_paren -= 1;
            if n_line > 0 && n_paren == 0 && !cur.is_empty() && !is_where {
                out.append(&mut cur);
                out.push(b'\n');
            }
        } else if (c | 0x20) == b'w' && n_paren == 0 && is_index && word(i, b"WHERE") {
            is_where = true;
        } else if is_where && (c | 0x20) == b'a' && n_paren == 0 && word(i, b"AND") {
            out.append(&mut cur);
            out.extend_from_slice(b"\n    ");
        }
        cur.push(c);
        if n_paren == 1
            && c_end == 0
            && (c == b'(' || c == b'\n' || (c == b',' && !ws_to_eol(i + 1)))
            && !is_where
        {
            if c == b'\n' {
                cur.pop();
            }
            out.append(&mut cur);
            out.extend_from_slice(b"\n  ");
            n_line += 1;
            while z.get(i + 1).is_some_and(|&d| sp(d)) {
                i += 1;
            }
        }
        i += 1;
    }
    out.extend_from_slice(&pretty_end(&cur, &z));
    out
}

/// The eponymous virtual tables the pin's `.schema PATTERN` lists that
/// hipp has (its `pragma_module_list` rows; the pin's own `completion`,
/// `fsdir` and `pragma_module_list` hipp lacks), with
/// the comment line it prints for each.
/// (The third field: a query that prepares only when hipp has it.)
const MODULE_SCHEMAS: [(&str, &str, &str); 3] = [
    (
        "dbstat",
        "/* dbstat(name,path,pageno,pagetype,ncell,payload,unused,mx_payload,pgoffset,pgsize) */",
        "SELECT * FROM dbstat LIMIT 0",
    ),
    (
        "fts3tokenize",
        "/* fts3tokenize(input,token,start,\"end\",position) */",
        "SELECT * FROM fts3tokenize WHERE input = ''",
    ),
    (
        "generate_series",
        "/* generate_series(value) */",
        "SELECT * FROM generate_series(1, 1)",
    ),
];

fn shell_quote_name(c: &[u8]) -> Vec<u8> {
    let plain = c
        .first()
        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        && c.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_');
    if plain
        && !SQL_KEYWORDS
            .iter()
            .any(|k| k.as_bytes().eq_ignore_ascii_case(c))
    {
        return c.to_vec();
    }
    let mut q = vec![b'"'];
    for &b in c {
        if b == b'"' {
            q.push(b'"');
        }
        q.push(b);
    }
    q.push(b'"');
    q
}

/// SQLite's keywords (sqlite.org/lang_keywords.html), for
/// `shell_quote_name`.
const SQL_KEYWORDS: [&str; 147] = [
    "ABORT",
    "ACTION",
    "ADD",
    "AFTER",
    "ALL",
    "ALTER",
    "ALWAYS",
    "ANALYZE",
    "AND",
    "AS",
    "ASC",
    "ATTACH",
    "AUTOINCREMENT",
    "BEFORE",
    "BEGIN",
    "BETWEEN",
    "BY",
    "CASCADE",
    "CASE",
    "CAST",
    "CHECK",
    "COLLATE",
    "COLUMN",
    "COMMIT",
    "CONFLICT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "CURRENT",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "DATABASE",
    "DEFAULT",
    "DEFERRABLE",
    "DEFERRED",
    "DELETE",
    "DESC",
    "DETACH",
    "DISTINCT",
    "DO",
    "DROP",
    "EACH",
    "ELSE",
    "END",
    "ESCAPE",
    "EXCEPT",
    "EXCLUDE",
    "EXCLUSIVE",
    "EXISTS",
    "EXPLAIN",
    "FAIL",
    "FILTER",
    "FIRST",
    "FOLLOWING",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GENERATED",
    "GLOB",
    "GROUP",
    "GROUPS",
    "HAVING",
    "IF",
    "IGNORE",
    "IMMEDIATE",
    "IN",
    "INDEX",
    "INDEXED",
    "INITIALLY",
    "INNER",
    "INSERT",
    "INSTEAD",
    "INTERSECT",
    "INTO",
    "IS",
    "ISNULL",
    "JOIN",
    "KEY",
    "LAST",
    "LEFT",
    "LIKE",
    "LIMIT",
    "MATCH",
    "MATERIALIZED",
    "NATURAL",
    "NO",
    "NOT",
    "NOTHING",
    "NOTNULL",
    "NULL",
    "NULLS",
    "OF",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OTHERS",
    "OUTER",
    "OVER",
    "PARTITION",
    "PLAN",
    "PRAGMA",
    "PRECEDING",
    "PRIMARY",
    "QUERY",
    "RAISE",
    "RANGE",
    "RECURSIVE",
    "REFERENCES",
    "REGEXP",
    "REINDEX",
    "RELEASE",
    "RENAME",
    "REPLACE",
    "RESTRICT",
    "RETURNING",
    "RIGHT",
    "ROLLBACK",
    "ROW",
    "ROWS",
    "SAVEPOINT",
    "SELECT",
    "SET",
    "TABLE",
    "TEMP",
    "TEMPORARY",
    "THEN",
    "TIES",
    "TO",
    "TRANSACTION",
    "TRIGGER",
    "UNBOUNDED",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VACUUM",
    "VALUES",
    "VIEW",
    "VIRTUAL",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
    "WITHOUT",
];

/// Format an `f64` the way SQLite's list mode prints reals: the
/// pin's CLI renders a REAL exactly as its core REAL-to-text
/// conversion (CAST AS TEXT) does — CI showed it (v0.16) — so this
/// is the core's `render_real`, the one source of truth.
fn fmt_real(f: f64) -> String {
    let mut t = hipp::arena::AVec::new();
    hipp::record::render_real(f, &mut t);
    String::from_utf8_lossy(t.as_slice()).into_owned()
}

/// `.dump`'s literal, as the pin shell's insert mode writes it: a
/// blob as `x'hex'` (v0.16 review fix: hipp wrote `X'HEX'`); a real
/// as `%.16g` (`1`, `1e+300`, `3e-05`), an infinity as `9e+999`; a
/// text up to its first NUL, quoted with `''` doubling, and as
/// `unistr('...')` — each control character `\uXXXX`, each `\`
/// doubled — when it holds one (v0.17 fix: hipp wrote `1.0`, `1e300`,
/// raw newlines).
fn dump_literal(v: Value<'_>) -> Vec<u8> {
    match v {
        Value::Blob(b) => {
            let mut out = b"x'".to_vec();
            for &c in b {
                out.extend_from_slice(format!("{c:02x}").as_bytes());
            }
            out.push(b'\'');
            out
        }
        Value::Real(f) if f.is_infinite() => {
            if f > 0.0 {
                b"9e+999".to_vec()
            } else {
                b"-9e+999".to_vec()
            }
        }
        Value::Real(f) => {
            let mut fmt = hipp::arena::AVec::new();
            fmt.extend_from_slice(b"%.16g");
            match hipp::func::printf::<()>(&[OwnedValue::Text(fmt), OwnedValue::Real(f)]) {
                Ok(OwnedValue::Text(t)) => t.as_slice().to_vec(),
                _ => fmt_real(f).into_bytes(),
            }
        }
        Value::Text(b) => {
            let b = &b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())];
            let esc = b.iter().any(|c| *c < 0x20);
            let mut out: Vec<u8> = if esc {
                b"unistr('".to_vec()
            } else {
                b"'".to_vec()
            };
            for &c in b {
                match c {
                    b'\'' => out.extend_from_slice(b"''"),
                    b'\\' if esc => out.extend_from_slice(b"\\\\"),
                    c if c < 0x20 => out.extend_from_slice(format!("\\u{c:04x}").as_bytes()),
                    c => out.push(c),
                }
            }
            out.extend_from_slice(if esc { b"')" } else { b"'" });
            out
        }
        v => fmt_literal(v),
    }
}

/// A name as the pin shell's `.dump` writes it after `INSERT INTO`
/// (its `quoteChar`): in `"..."` unless it is a letter or `_` then
/// letters, digits and `_`, and no keyword (v0.17 fix: hipp wrote
/// every name bare, and could not read a table back whose name needs
/// quoting).
fn dump_name(n: &[u8]) -> Vec<u8> {
    let plain = n
        .first()
        .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
        && n.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
        && !KEYWORDS
            .iter()
            .any(|k| k.as_bytes().eq_ignore_ascii_case(n));
    if plain {
        return n.to_vec();
    }
    let mut out = vec![b'"'];
    for &c in n {
        if c == b'"' {
            out.push(b'"');
        }
        out.push(c);
    }
    out.push(b'"');
    out
}

/// The pin's keywords (`sqlite3_keyword_check`).
const KEYWORDS: &[&str] = &[
    "ABORT",
    "ACTION",
    "ADD",
    "AFTER",
    "ALL",
    "ALTER",
    "ALWAYS",
    "ANALYZE",
    "AND",
    "AS",
    "ASC",
    "ATTACH",
    "AUTOINCREMENT",
    "BEFORE",
    "BEGIN",
    "BETWEEN",
    "BY",
    "CASCADE",
    "CASE",
    "CAST",
    "CHECK",
    "COLLATE",
    "COLUMN",
    "COMMIT",
    "CONFLICT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "CURRENT",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "DATABASE",
    "DEFAULT",
    "DEFERRABLE",
    "DEFERRED",
    "DELETE",
    "DESC",
    "DETACH",
    "DISTINCT",
    "DO",
    "DROP",
    "EACH",
    "ELSE",
    "END",
    "ESCAPE",
    "EXCEPT",
    "EXCLUDE",
    "EXCLUSIVE",
    "EXISTS",
    "EXPLAIN",
    "FAIL",
    "FILTER",
    "FIRST",
    "FOLLOWING",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GENERATED",
    "GLOB",
    "GROUP",
    "GROUPS",
    "HAVING",
    "IF",
    "IGNORE",
    "IMMEDIATE",
    "IN",
    "INDEX",
    "INDEXED",
    "INITIALLY",
    "INNER",
    "INSERT",
    "INSTEAD",
    "INTERSECT",
    "INTO",
    "IS",
    "ISNULL",
    "JOIN",
    "KEY",
    "LAST",
    "LEFT",
    "LIKE",
    "LIMIT",
    "MATCH",
    "MATERIALIZED",
    "NATURAL",
    "NO",
    "NOT",
    "NOTHING",
    "NOTNULL",
    "NULL",
    "NULLS",
    "OF",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OTHERS",
    "OUTER",
    "OVER",
    "PARTITION",
    "PLAN",
    "PRAGMA",
    "PRECEDING",
    "PRIMARY",
    "QUERY",
    "RAISE",
    "RANGE",
    "RECURSIVE",
    "REFERENCES",
    "REGEXP",
    "REINDEX",
    "RELEASE",
    "RENAME",
    "REPLACE",
    "RESTRICT",
    "RETURNING",
    "RIGHT",
    "ROLLBACK",
    "ROW",
    "ROWS",
    "SAVEPOINT",
    "SELECT",
    "SET",
    "TABLE",
    "TEMP",
    "TEMPORARY",
    "THEN",
    "TIES",
    "TO",
    "TRANSACTION",
    "TRIGGER",
    "UNBOUNDED",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VACUUM",
    "VALUES",
    "VIEW",
    "VIRTUAL",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
    "WITHOUT",
];

/// SQL literal rendering for `.dump`: text quoted with `''`
/// doubling, blobs as `X'HEX'`, reals round-trip exact.
fn fmt_literal(v: Value<'_>) -> Vec<u8> {
    match v {
        Value::Null => b"NULL".to_vec(),
        Value::Integer(i) => i.to_string().into_bytes(),
        Value::Real(f) => format!("{f:?}").into_bytes(),
        Value::Text(b) => {
            let mut out = vec![b'\''];
            for &c in b {
                if c == b'\'' {
                    out.push(b'\'');
                }
                out.push(c);
            }
            out.push(b'\'');
            out
        }
        Value::Blob(b) => {
            let mut out = b"X'".to_vec();
            for &c in b {
                out.extend_from_slice(format!("{c:02X}").as_bytes());
            }
            out.push(b'\'');
            out
        }
    }
}

/// The oracle shell's EXPLAIN QUERY PLAN rendering (`eqp_render`):
/// `QUERY PLAN`, then each row under its parent, `|--` before a row
/// with a later sibling and `` `-- `` before the last, children
/// indented by `|  ` or three blanks; nothing for a plan with no
/// rows. Like the shell's 100-byte prefix buffer, it stops descending
/// past 31 levels.
fn eqp_render(out: &mut dyn Write, rows: &[(i64, i64, Vec<u8>)]) {
    fn level(out: &mut dyn Write, rows: &[(i64, i64, Vec<u8>)], parent: i64, prefix: &mut Vec<u8>) {
        let kids: Vec<&(i64, i64, Vec<u8>)> = rows.iter().filter(|r| r.1 == parent).collect();
        for (i, r) in kids.iter().enumerate() {
            let more = i + 1 < kids.len();
            let _ = out.write_all(prefix);
            let _ = out.write_all(if more { b"|--" } else { b"`--" });
            let _ = out.write_all(&r.2);
            let _ = out.write_all(b"\n");
            if prefix.len() < 100 - 7 && r.0 != parent {
                let n = prefix.len();
                prefix.extend_from_slice(if more { b"|  " } else { b"   " });
                level(out, rows, r.0, prefix);
                prefix.truncate(n);
            }
        }
    }
    if rows.is_empty() {
        return;
    }
    let _ = out.write_all(b"QUERY PLAN\n");
    level(out, rows, 0, &mut Vec::new());
}

/// Run one SQL statement, writing its rows in the current output mode
/// (v0.17: `.mode`, `.headers`, `.nullvalue`, ...; `render`). `Err`
/// carries the pin shell's error text (`err_msg`).
async fn run_statement<S: hipp::Storage>(
    db: &mut Connection<S>,
    sql: &str,
    rest: &str,
    io: &mut shell::Io,
) -> Result<(), String>
where
    S::Error: core::fmt::Debug,
{
    match run_statement_inner(db, sql, io).await {
        Ok(()) => Ok(()),
        Err((phase, e)) => Err(err_msg(db, phase, &e, rest)),
    }
}

/// When a statement failed: the pin shell's `save_err_msg` phases.
#[derive(Clone, Copy)]
enum Phase {
    Prepare,
    Step,
}

/// The pin shell's error text for a failed statement. A prepare error
/// is `save_err_msg`'s: `in prepare, MSG`, the primary result code when
/// above 1, and for an error with an offset the context lines
/// (`shell_error_context`) over `rest`, the text from the statement on.
/// A step error is the bare message, as the pin's query-result
/// formatter (`qrfResetStmt`) reports it: its line reads `Error ...:
/// UNIQUE constraint failed: t.a`, no code.
fn err_msg<S: hipp::Storage>(
    db: &Connection<S>,
    phase: Phase,
    e: &hipp::Error<S::Error>,
    rest: &str,
) -> String {
    use std::fmt::Write as _;
    let mut m = String::from(match phase {
        Phase::Prepare => "in prepare, ",
        Phase::Step => "",
    });
    match e {
        // (A trigger's RAISE() message is the error's text.)
        hipp::Error::Schema {
            kind: SchemaKind::RaiseAbort | SchemaKind::RaiseRollback | SchemaKind::RaiseFail,
        } => m.push_str(&String::from_utf8_lossy(db.raise_message().as_slice())),
        // The connection's message names the object (v0.17, #54):
        // `no such table: t`, `UNIQUE constraint failed: t.a`.
        _ => m.push_str(&db.error_message()),
    }
    let rc = e.result_code().primary().get();
    if rc > 1 && matches!(phase, Phase::Prepare) {
        let _ = write!(m, " ({rc})");
    }
    // (The connection knows where the pin places a named error, or that
    // it does not, and falls back to the error's own offset: v0.17, #54.)
    let off = db.error_offset();
    // (A limit has none on the pin.)
    let off = off.filter(|_| !m.contains("Expression tree is too large"));
    if let (Phase::Prepare, Some(off)) = (phase, off) {
        m.push_str(&error_context(rest, off));
    }
    m
}

/// The pin shell's `shell_error_context`: the SQL around byte `off`
/// (at most 50 bytes before it, 78 in all, blanks as spaces) and a
/// pointer to it.
fn error_context(sql: &str, off: usize) -> String {
    let z = sql.as_bytes();
    if off >= z.len() {
        return String::new();
    }
    let (mut start, mut at) = (0usize, off);
    while at > 50 {
        at -= 1;
        start += 1;
        while start < z.len() && z[start] & 0xc0 == 0x80 {
            start += 1;
            at = at.saturating_sub(1);
        }
    }
    let rest = &z[start..];
    let mut len = rest.len();
    if len > 78 {
        len = 78;
        while len > 0 && rest[len] & 0xc0 == 0x80 {
            len -= 1;
        }
    }
    let code: Vec<u8> = rest[..len]
        .iter()
        .map(|&b| {
            if b.is_ascii_whitespace() || b == 0x0b {
                b' '
            } else {
                b
            }
        })
        .collect();
    let code = String::from_utf8_lossy(&code);
    if at < 25 {
        format!("\n  {code}\n  {:at$}^--- error here", "")
    } else {
        format!("\n  {code}\n  {:w$}error here ---^", "", w = at - 14)
    }
}

/// What a parameter the `.parameter` table does not have is bound to
/// (v0.17, #65: the pin's names for values that SQL has no literal for).
fn named_value(name: &str, last_time: f64) -> OwnedValue {
    let real = |r: f64| OwnedValue::from_value(Value::Real(r));
    // (`_NAN` and `_INF` are LIKE patterns: any one character first.)
    if name.len() == 4 && name[1..].eq_ignore_ascii_case("nan") {
        real(f64::NAN)
    } else if name.len() == 4 && name[1..].eq_ignore_ascii_case("inf") {
        real(f64::INFINITY)
    } else if let Some(n) = name.strip_prefix("$int_") {
        let digits = n.strip_prefix('-').unwrap_or(n);
        let end = digits.bytes().take_while(u8::is_ascii_digit).count();
        let end = n.len() - digits.len() + end;
        OwnedValue::from_value(Value::Integer(n[..end].parse().unwrap_or(0)))
    } else if let Some(t) = name.strip_prefix("$text_") {
        OwnedValue::from_value(Value::Text(t.as_bytes()))
    } else if name == "$TIMER" {
        real(last_time)
    } else {
        OwnedValue::from_value(Value::Null)
    }
}

/// `run_statement`'s work: the error with the phase it failed in.
async fn run_statement_inner<S: hipp::Storage>(
    db: &mut Connection<S>,
    sql: &str,
    io: &mut shell::Io,
) -> Result<(), (Phase, hipp::Error<S::Error>)>
where
    S::Error: core::fmt::Debug,
{
    let mut st = db.prepare(sql).await.map_err(|e| (Phase::Prepare, e))?;
    // `.eqp on` (v0.17, #65): the statement's query plan first, as the
    // pin's `shell_exec` shows it before binding and running it.
    if io.modes.now.eqp && st.is_explain() == 0 {
        drop(st);
        let eqp = format!("EXPLAIN QUERY PLAN {sql}");
        if let Ok(mut q) = db.prepare(&eqp).await {
            let mut rows: Vec<(i64, i64, Vec<u8>)> = Vec::new();
            while let Ok(Step::Row) = q.step().await {
                rows.push((
                    q.column_i64(0).unwrap_or(0),
                    q.column_i64(1).unwrap_or(0),
                    q.column_bytes(3).unwrap_or(&[]).to_vec(),
                ));
            }
            drop(q);
            eqp_render(&mut io.out, &rows);
        }
        st = db.prepare(sql).await.map_err(|e| (Phase::Prepare, e))?;
    }
    let trace = &io.trace;
    let mut values: Vec<Vec<u8>> = Vec::new();
    // The oracle shell's `bind_prepared_stmt`: each parameter
    // from the `.parameter` table by name, else NULL.
    for i in 1..=st.parameter_count() {
        let key = st
            .parameter_name(i)
            .map_or_else(|| format!("?{i}"), str::to_string);
        let own;
        let v = match io.params.get(&key) {
            Some(v) => v.as_value(),
            None => {
                own = named_value(&key, io.last_time);
                own.as_value()
            }
        };
        if trace.on() {
            values.push(fmt_literal(v));
        }
        st.bind_value(i, v).map_err(|e| (Phase::Prepare, e))?;
    }
    let traced = trace.on().then(|| {
        let number = |name: &str| {
            (1..=st.parameter_count())
                .find(|i| st.parameter_name(*i) == Some(name))
                .unwrap_or(0)
        };
        let value = |i: usize| {
            let v = i.checked_sub(1).and_then(|i| values.get(i));
            v.map_or("NULL".into(), |v| String::from_utf8_lossy(v).into_owned())
        };
        trace.text(sql, &number, &value)
    });
    let started = std::time::Instant::now();
    if let Some(sql) = &traced {
        io.trace.step(&mut io.out, sql, false);
    }
    // EXPLAIN QUERY PLAN (v0.16): the oracle shell's tree.
    if st.is_explain() == 2 && io.modes.now.explain {
        let mut rows: Vec<(i64, i64, Vec<u8>)> = Vec::new();
        while let Step::Row = st.step().await.map_err(|e| (Phase::Step, e))? {
            rows.push((
                st.column_i64(0).unwrap_or(0),
                st.column_i64(1).unwrap_or(0),
                st.column_bytes(3).unwrap_or(&[]).to_vec(),
            ));
        }
        eqp_render(&mut io.out, &rows);
        return Ok(());
    }
    // Step to completion, writing every row (a statement whose
    // planning waited for its bindings knows its columns only once
    // stepped, so the names are read then). The names are the
    // library's (`Statement::column_name`); only the modes that show
    // them ask for them.
    let shell::Io {
        modes, out, trace, ..
    } = io;
    let mode = &modes.now;
    let mut emit: Option<render::Emit> = None;
    let mut rows = 0;
    let wants = mode.wants_names();
    let names = |st: &hipp::Statement<'_, S>, w: usize| -> Vec<Vec<u8>> {
        // (The renderer sizes its rows by the names: a mode that
        // shows none still gets one per column.)
        (0..w)
            .map(|i| match st.column_name(i) {
                Some(n) if wants => n.to_vec(),
                _ => format!("column{}", i + 1).into_bytes(),
            })
            .collect()
    };
    let www = mode.is("www");
    if www {
        let _ = out.write_all(b"</PRE>\n<TABLE border='1' cellspacing='0' cellpadding='2'>\n");
    }
    let failed = loop {
        match st.step().await {
            Ok(Step::Row) => {}
            Ok(_) => break None,
            Err(e) => break Some(e),
        }
        rows += 1;
        if let Some(sql) = &traced {
            trace.step(out, sql, true);
        }
        let w = st.column_count();
        let vals: Vec<render::Val> = (0..w)
            .map(|i| render::Val::of(st.column_value(i).unwrap_or(Value::Null)))
            .collect();
        let e = emit.get_or_insert_with(|| mode.emit(names(&st, w)));
        e.row(&vals, out);
    };
    if let Some(sql) = &traced {
        trace.done(out, sql, started.elapsed());
    }
    // (The count mode counts every statement's rows, none included. A
    // failed statement's rows are finished before its error is reported:
    // v0.17, #65.)
    let w = st.column_count();
    if w > 0 || rows > 0 || mode.counts() {
        let emit = emit.unwrap_or_else(|| mode.emit(names(&st, w)));
        if failed.is_none() {
            emit.finish(out);
        } else {
            emit.finish_failed(out);
        }
    }
    if www {
        let _ = out.write_all(b"</TABLE>\n<PRE>");
        // (The pin reports no error of a statement shown so.)
        return Ok(());
    }
    failed.map_or(Ok(()), |e| Err((Phase::Step, e)))
}

/// Split a script into statements on `;` outside of string
/// literals, quoted identifiers and comments. A `CREATE [TEMP]
/// TRIGGER` statement runs to a `;` that follows `; END` (blanks and
/// comments between), exactly as the oracle shell's
/// `sqlite3_complete` state machine reads it.
fn split_statements(script: &str) -> Vec<String> {
    split_script(script).0
}

/// `split_statements`, also returning whether the script ends on a
/// complete statement (nothing but blanks after the last one).
fn split_script(script: &str) -> (Vec<String>, bool) {
    // The states of the pin's `sqlite3_complete`.
    const START: u8 = 1;
    const NORMAL: u8 = 2;
    const EXPLAIN: u8 = 3;
    const CREATE: u8 = 4;
    const TRIGGER: u8 = 5;
    const SEMI: u8 = 6;
    const END: u8 = 7;
    // Tokens: 0 `;`, 1 blank / comment, 2 other, 3 EXPLAIN, 4
    // CREATE, 5 TEMP / TEMPORARY, 6 TRIGGER, 7 END.
    const TRANS: [[u8; 8]; 8] = [
        [START, 0, NORMAL, EXPLAIN, CREATE, NORMAL, NORMAL, NORMAL],
        [
            START, START, NORMAL, EXPLAIN, CREATE, NORMAL, NORMAL, NORMAL,
        ],
        [
            START, NORMAL, NORMAL, NORMAL, NORMAL, NORMAL, NORMAL, NORMAL,
        ],
        [
            START, EXPLAIN, EXPLAIN, NORMAL, CREATE, NORMAL, NORMAL, NORMAL,
        ],
        [
            START, CREATE, NORMAL, NORMAL, NORMAL, CREATE, TRIGGER, NORMAL,
        ],
        [
            SEMI, TRIGGER, TRIGGER, TRIGGER, TRIGGER, TRIGGER, TRIGGER, TRIGGER,
        ],
        [SEMI, SEMI, TRIGGER, TRIGGER, TRIGGER, TRIGGER, TRIGGER, END],
        [
            START, END, TRIGGER, TRIGGER, TRIGGER, TRIGGER, TRIGGER, TRIGGER,
        ],
    ];
    let b = script.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut state = START;
    while i < b.len() {
        let tok: usize = match b[i] {
            b';' => {
                i += 1;
                0
            }
            c if c.is_ascii_whitespace() => {
                i += 1;
                1
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                1
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
                1
            }
            q @ (b'\'' | b'"' | b'`' | b'[') => {
                let close = if q == b'[' { b']' } else { q };
                i += 1;
                while i < b.len() && b[i] != close {
                    i += 1;
                }
                i = (i + 1).min(b.len());
                2
            }
            c if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 => {
                let a = i;
                while i < b.len()
                    && (b[i].is_ascii_alphanumeric()
                        || b[i] == b'_'
                        || b[i] == b'$'
                        || b[i] >= 0x80)
                {
                    i += 1;
                }
                let w = &b[a..i];
                let is = |k: &str| w.eq_ignore_ascii_case(k.as_bytes());
                if is("EXPLAIN") {
                    3
                } else if is("CREATE") {
                    4
                } else if is("TEMP") || is("TEMPORARY") {
                    5
                } else if is("TRIGGER") {
                    6
                } else if is("END") {
                    7
                } else {
                    2
                }
            }
            _ => {
                i += 1;
                2
            }
        };
        state = TRANS[usize::from(state)][tok];
        if tok == 0 && state == START {
            let s = script[start..i].trim();
            if !s.is_empty() {
                out.push(s.to_string());
            }
            start = i;
        }
    }
    // An unterminated tail keeps its trailing whitespace: a CREATE
    // TABLE with options or a CREATE INDEX stores it, as on the pin.
    let tail = script[start..].trim_start();
    let complete = tail.trim_end().is_empty();
    if !complete {
        out.push(tail.to_string());
    }
    (out, complete)
}

/// `.parameter set KEY VALUE`'s value (v0.16): VALUE as an SQL
/// expression when it is one (`5`, `2.5`, `x'01'`, `'text'`,
/// `1+2`), else the text itself — the oracle shell's two-try
/// `REPLACE INTO temp.sqlite_parameters ... VALUES(%Q,%s)`.
async fn parameter_value<S: hipp::Storage>(db: &mut Connection<S>, text: &str) -> OwnedValue
where
    S::Error: core::fmt::Debug,
{
    if let Ok(mut st) = db.prepare(&format!("SELECT {text}")).await
        && st.column_count() == 1
        && st.parameter_count() == 0
        && let Ok(Step::Row) = st.step().await
    {
        return OwnedValue::from_value(st.column_value(0).unwrap_or(Value::Null));
    }
    OwnedValue::from_value(Value::Text(text.as_bytes()))
}

/// The pin's limits as `.limit` lists them (`%20s %d`), in its order:
/// hipp enforces the ones it has at these values (the pin's defaults)
/// and models no VDBE, worker threads or trigger-step count.
const LIMITS: [(&str, i64); 15] = [
    ("length", 1_000_000_000),
    ("sql_length", 1_000_000_000),
    ("column", 2000),
    ("expr_depth", 1000),
    ("parser_depth", 2500),
    ("compound_select", 500),
    ("vdbe_op", 250_000_000),
    ("function_arg", 1000),
    ("attached", 10),
    ("like_pattern_length", 50000),
    ("variable_number", 32766),
    ("trigger_depth", 1000),
    ("worker_threads", 0),
    ("schema", 10_000_000),
    ("trigger_steps", 65000),
];

/// The limits `.limit` can change: how deep expressions, the parser's
/// stack and triggers may go, and a number of threads hipp starts none
/// of.
#[derive(Debug, Clone, Default)]
pub struct Limits {
    set: [Option<i64>; LIMITS.len()],
}

/// `.limit ?NAME? ?VALUE?`: the limits, one, or changing one.
fn limits(args: &Args, slot: &mut shell::Slot, io: &mut shell::Io) -> Result<(), Fault> {
    let line = |i: usize, set: &Limits| {
        let (name, value) = LIMITS[i];
        format!("{name:>20} {}\n", set.set[i].unwrap_or(value))
    };
    if args.len() > 3 {
        return fail("Usage: .limit NAME ?NEW-VALUE?");
    }
    let Some(name) = args.get(1) else {
        for i in 0..LIMITS.len() {
            io.out.console(&line(i, &slot.limits));
        }
        return Ok(());
    };
    let hits: Vec<usize> = (0..LIMITS.len())
        .filter(|i| {
            let n = LIMITS[*i].0.as_bytes();
            n.get(..name.len())
                .is_some_and(|n| n.eq_ignore_ascii_case(name.as_bytes()))
        })
        .collect();
    let i = match hits.as_slice() {
        [one] => *one,
        [] => {
            return fail(format_args!(
                "unknown limit: \"{name}\"\nenter \".limits\" with no arguments for a list."
            ));
        }
        _ => return fail(format_args!("ambiguous limit: \"{name}\"")),
    };
    let Some(value) = args.get(2) else {
        io.out.console(&line(i, &slot.limits));
        return Ok(());
    };
    // (A C `int`: `sqlite3_limit` leaves the limit for a negative one,
    // and goes no higher than the limit the build has.)
    let value = i64::from(integer_value(value) as i32);
    let (name, most) = LIMITS[i];
    let now = slot.limits.set[i].unwrap_or(LIMITS[i].1);
    if value < 0 || value.min(most) == now {
        return Ok(());
    }
    let depth = usize::try_from(value.min(most)).ok();
    let set = match name {
        "expr_depth" => (depth, None, None),
        "parser_depth" => (None, depth, None),
        "trigger_depth" => (None, None, depth),
        _ => {
            return fail(format_args!(
                "Error: .limit {name} cannot be changed in hipp"
            ));
        }
    };
    if let Some(db) = slot.db.as_mut() {
        db.conn.set_depth_limits(set.0, set.1, set.2);
    }
    slot.limits.set[i] = Some(value.min(most));
    Ok(())
}

/// The argument errors of a database command, reported before the
/// database is opened (the pin opens it only once they pass).
fn db_precheck(cmd: &str, args: &Args) -> Result<(), Fault> {
    let words = args.words();
    let mut pattern = false;
    let mut words = words.iter().enumerate().skip(1);
    match cmd {
        // (`--indent` changes nothing on the 3.54.1 pin's
        // `.fullschema`.)
        "fullschema" => match args.get(1) {
            None => Ok(()),
            Some(_) if args.len() == 2 && args.option(1) == Some("indent") => Ok(()),
            Some(_) => fail("Usage: .fullschema ?--indent?"),
        },
        "schema" => {
            for (_, t) in words {
                match option_name(t) {
                    Some("indent" | "nosys" | "debug") => {}
                    Some(_) => return fail(format_args!("Unknown option: \"{t}\"")),
                    None if !pattern => pattern = true,
                    None => {
                        return fail("Usage: .schema ?--indent? ?--nosys? ?LIKE-PATTERN?");
                    }
                }
            }
            Ok(())
        }
        "indexes" => {
            for (i, t) in words {
                match option_name(t) {
                    Some("a" | "all" | "sys" | "expr" | "debug") => {}
                    Some(_) => return Err(ArgError::new(i, "unknown option").into()),
                    None if pattern => {
                        return Err(ArgError::new(i, "unknown argument").into());
                    }
                    None => pattern = true,
                }
            }
            Ok(())
        }
        "dump" => {
            const KNOWN: [&str; 4] = ["data-only", "nosys", "preserve-rowids", "newlines"];
            match words.find(|(_, t)| option_name(t).is_some_and(|o| !KNOWN.contains(&o))) {
                Some((i, _)) => Err(ArgError::new(i, "unknown option").into()),
                None => Ok(()),
            }
        }
        _ => Ok(()),
    }
}

/// A dot-command that reads the database (v0.17: `.tables`,
/// `.indexes`, `.schema`, `.fullschema`, `.databases`, `.dump`,
/// `.parameter`, `.limit`). `Err` when it failed (its message
/// printed).
async fn db_command<S: hipp::Storage>(
    db: &mut Connection<S>,
    cmd: &str,
    args: &Args,
    io: &mut shell::Io,
    read_only: bool,
) -> Result<(), Fault>
where
    S::Error: core::fmt::Debug,
{
    let a: Vec<&str> = args.words().iter().map(String::as_str).collect();
    let out = &mut io.out;
    let now = &io.modes.now;
    match cmd {
        "parameter" => {
            match &a[1..] {
                ["clear"] => io.params.clear(),
                ["init"] => {}
                ["list"] => {
                    let len = io.params.keys().map(|k| k.len()).max().unwrap_or(0).min(40);
                    for (k, v) in io.params.iter() {
                        let _ = out.write_all(format!("{k:<len$} ").as_bytes());
                        let _ = out.write_all(&fmt_literal(v.as_value()));
                        let _ = out.write_all(b"\n");
                    }
                }
                ["set", key, value] => {
                    let v = parameter_value(db, value).await;
                    io.params.insert((*key).to_string(), v);
                }
                ["unset", key] => {
                    io.params.remove(*key);
                }
                // (v0.17: as the pin, its help text, and no error.)
                _ => {
                    let _ = out.write_all(help::help(Some("parameter")).as_bytes());
                }
            }
            Ok(())
        }
        "tables" => {
            // The pin's `.tables ?PATTERN?`: the tables and views of
            // every database (`temp.x`, `aux.x` for the others; no
            // `sqlite_` names) whose name is LIKE the pattern, sorted,
            // in its column grid.
            let pat = a.get(1).copied();
            let mut names: Vec<Vec<u8>> = Vec::new();
            for d in &if a.len() <= 2 {
                databases(db)
            } else {
                Vec::new()
            } {
                let sql = format!(
                    "SELECT name FROM \"{}\".sqlite_schema WHERE type IN ('table','view')",
                    d.replace('"', "\"\"")
                );
                let Ok(mut st) = db.prepare(&sql).await else {
                    continue;
                };
                while let Ok(Step::Row) = st.step().await {
                    let name = st.column_bytes(0).unwrap_or_default();
                    if !help::like_esc(b"sqlite\\_%", name, Some(b'\\'))
                        && pat.is_none_or(|p| help::like(p.as_bytes(), name))
                    {
                        names.push(qualified(d, name));
                    }
                }
            }
            names.sort();
            let mut b = Vec::new();
            now.grid(b"name", names, &mut b);
            let _ = out.write_all(&b);
            Ok(())
        }
        "indexes" => {
            // The pin's `.indexes ?PATTERN?`: the indexes whose name
            // holds the pattern; `--all` adds the automatic ones,
            // `--sys` shows only those, `--expr` only the ones on an
            // expression or a generated column.
            let (mut all, mut sys, mut expr, mut debug) = (false, false, false, false);
            let mut pat: Option<&str> = None;
            for t in &a[1..] {
                match option_name(t) {
                    Some("a" | "all") => all = true,
                    Some("sys") => (sys, all) = (true, false),
                    Some("expr") => (expr, all) = (true, false),
                    Some(_) => debug = true,
                    None => pat = Some(t),
                }
            }
            if debug {
                out.console(&indexes_sql(all && !expr, sys, expr, pat));
                return Ok(());
            }
            let mut names: Vec<Vec<u8>> = Vec::new();
            for d in &databases(db) {
                let q = d.replace('"', "\"\"");
                let sql = format!(
                    "SELECT name, tbl_name FROM \"{q}\".sqlite_schema WHERE type = 'index'"
                );
                let mut found: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
                if let Ok(mut st) = db.prepare(&sql).await {
                    while let Ok(Step::Row) = st.step().await {
                        found.push((
                            st.column_bytes(0).unwrap_or_default().to_vec(),
                            st.column_bytes(1).unwrap_or_default().to_vec(),
                        ));
                    }
                }
                for (name, tbl) in found {
                    let auto = help::like_esc(b"sqlite\\_autoindex\\_%", &name, Some(b'\\'));
                    if sys && !auto
                        || !(all || sys) && help::like_esc(b"sqlite\\_%", &name, Some(b'\\'))
                    {
                        continue;
                    }
                    if let Some(p) = pat
                        && !help::like(format!("%{p}%").as_bytes(), &name)
                    {
                        continue;
                    }
                    if expr && !has_expression(db, &q, &name, &tbl).await {
                        continue;
                    }
                    names.push(qualified(d, &name));
                }
            }
            names.sort();
            let mut b = Vec::new();
            now.grid(
                b"if(t.schema='main',i.name,t.schema||'.'||i.name)",
                names,
                &mut b,
            );
            let _ = out.write_all(&b);
            Ok(())
        }
        "schema" => {
            // `.schema ?--indent? ?--nosys? ?LIKE-PATTERN?` (its
            // arguments checked by `db_precheck`).
            let mut sel = SchemaSel {
                pat: None,
                nosys: false,
                indent: false,
            };
            let mut debug = false;
            for t in &a[1..] {
                match option_name(t) {
                    Some("indent") => sel.indent = true,
                    Some("nosys") => sel.nosys = true,
                    Some(_) => debug = true,
                    None => sel.pat = Some(t),
                }
            }
            // A pattern LIKE the schema table's names shows its own
            // declaration first.
            if let Some(p) = sel.pat {
                let like = |n: &str| help::like_esc(p.as_bytes(), n.as_bytes(), Some(b'\\'));
                let which = if like("sqlite_master") || like("sqlite_schema") {
                    Some("")
                } else if like("sqlite_temp_master") || like("sqlite_temp_schema") {
                    Some("temp.")
                } else {
                    None
                };
                if let Some(pre) = which {
                    let _ = write!(
                        out,
                        "CREATE TABLE {pre}sqlite_schema (\n  type text,\n  name text,\n  \
                         tbl_name text,\n  rootpage integer,\n  sql text\n);\n"
                    );
                }
            }
            if debug {
                let _ = writeln!(out, "SQL: {};", schema_sql(db, &sel));
                return Ok(());
            }
            let mut texts = Vec::new();
            print_schema(db, &sel, &mut texts, false, None).await;
            // The TEMP database's objects follow, named `temp.`, as
            // the oracle shell prints them.
            if db.temp_db().is_some() {
                print_schema(db, &sel, &mut texts, true, None).await;
            }
            // Then each attached database's (v0.16), `name.`-prefixed.
            let mut i = 0;
            while db.attached_db(i).is_some() {
                print_schema(db, &sel, &mut texts, false, Some(i)).await;
                i += 1;
            }
            // With a pattern, the eponymous virtual tables it matches,
            // by name, after every database's objects.
            if sel.pat.is_some() {
                for (name, line, probe) in MODULE_SCHEMAS {
                    if sel.keeps(name.as_bytes(), name.as_bytes())
                        && db.prepare(probe).await.is_ok()
                    {
                        texts.push(line.as_bytes().to_vec());
                    }
                }
            }
            now.texts(texts, b"\n", out);
            Ok(())
        }
        "fullschema" => {
            // The pin's `.fullschema`: every schema text but the
            // `sqlite_` tables', main and TEMP together in rowid
            // order, then the statistics as `.dump` writes them.
            // (Its arguments are checked by `db_precheck`.)
            // (Main and TEMP read apart and merged by rowid, main first:
            // hipp reads no compound of the two schema tables.)
            let mut rows: Vec<(i64, u8, Vec<u8>)> = Vec::new();
            let mut srcs = vec![(0u8, "main.sqlite_schema")];
            if db.temp_db().is_some() {
                srcs.push((1, "sqlite_temp_schema"));
            }
            for (k, tbl) in srcs {
                let sql = format!(
                    "SELECT rowid, sql FROM {tbl} WHERE type != 'meta' AND sql NOTNULL \
                     AND name NOT LIKE 'sqlite_%'"
                );
                if let Ok(mut st) = db.prepare(&sql).await {
                    while let Ok(Step::Row) = st.step().await {
                        rows.push((
                            st.column_i64(0).unwrap_or(0),
                            k,
                            st.column_bytes(1).unwrap_or_default().to_vec(),
                        ));
                    }
                }
            }
            rows.sort_by_key(|r| (r.0, r.1));
            let texts = rows.iter().map(|r| complete_sql(&r.2)).collect();
            now.texts(texts, b";\n", out);
            let stats = db
                .tables()
                .iter()
                .any(|t| matches!(t.name, b"sqlite_stat1" | b"sqlite_stat3" | b"sqlite_stat4"));
            if !stats {
                let _ = out.write_all(b"/* No STAT tables available */\n");
                return Ok(());
            }
            let _ = out.write_all(b"ANALYZE sqlite_schema;\n");
            if db.tables().iter().any(|t| t.name == b"sqlite_stat1")
                && let Ok(mut st) = db.prepare("SELECT * FROM sqlite_stat1").await
            {
                let mut e = now.dump(b"sqlite_stat1".to_vec());
                while let Ok(Step::Row) = st.step().await {
                    e.row(&row_values(&st), out);
                }
                e.finish(out);
            }
            let _ = out.write_all(b"ANALYZE sqlite_schema;\n");
            Ok(())
        }
        "databases" => {
            // `name: file r/w`, `""` for a database without a file,
            // as the oracle shell prints `PRAGMA database_list`.
            let mut names: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
            if let Ok(mut st) = db.prepare("PRAGMA database_list").await {
                while let Ok(Step::Row) = st.step().await {
                    let text = |i| st.column_bytes(i).unwrap_or_default().to_vec();
                    names.push((text(1), text(2)));
                }
            }
            for (name, file) in names {
                let writing = match name.as_slice() {
                    b"main" => db.in_transaction(),
                    b"temp" => db.temp_db().is_some_and(Connection::in_transaction),
                    n => (0..)
                        .map_while(|i| db.attached_db(i))
                        .any(|(a, c)| a == n && c.in_transaction()),
                };
                // (Each by how it was opened itself: `mode=ro`.)
                let read_only = match name.as_slice() {
                    b"main" => read_only,
                    b"temp" => false,
                    n => (0..)
                        .map_while(|i| db.attached_db(i))
                        .any(|(a, c)| a == n && c.storage().read_only()),
                };
                let line = [
                    name.as_slice(),
                    b": ",
                    if file.is_empty() { b"\"\"" } else { &file },
                    if read_only { b" r/o" } else { b" r/w" },
                    if writing { b" write-txn" } else { b"" },
                    b"\n",
                ];
                let _ = out.write_all(&line.concat());
            }
            Ok(())
        }
        "dump" => dump(db, args, now, out).await,
        _ => Ok(()),
    }
}

/// Whether an index is on an expression or a virtual generated column.
async fn has_expression<S: hipp::Storage>(
    db: &mut Connection<S>,
    schema: &str,
    name: &[u8],
    table: &[u8],
) -> bool
where
    S::Error: core::fmt::Debug,
{
    let quoted = |n: &[u8]| String::from_utf8_lossy(n).replace('"', "\"\"");
    let mut generated = Vec::new();
    let sql = format!("PRAGMA \"{schema}\".table_xinfo(\"{}\")", quoted(table));
    if let Ok(mut st) = db.prepare(&sql).await {
        while let Ok(Step::Row) = st.step().await {
            if st.column_i64(6) == Some(2) {
                generated.push(st.column_i64(0));
            }
        }
    }
    let sql = format!("PRAGMA \"{schema}\".index_xinfo(\"{}\")", quoted(name));
    let mut has = false;
    if let Ok(mut st) = db.prepare(&sql).await {
        while let Ok(Step::Row) = st.step().await {
            let cid = st.column_i64(1);
            has |= cid == Some(-2) || st.column_i64(5) == Some(1) && generated.contains(&cid);
        }
    }
    has
}

/// The query the pin's `.indexes` runs, which its `--debug` shows.
fn indexes_sql(all: bool, sys: bool, expr: bool, pattern: Option<&str>) -> String {
    let mut sql = "SELECT if(t.schema='main',i.name,t.schema||'.'||i.name)\n\
         FROM pragma_table_list t, pragma_index_list(t.name,t.schema) i\n"
        .to_string();
    let mut terms: Vec<String> = Vec::new();
    if expr {
        terms.push(
            "(EXISTS(SELECT 1 FROM pragma_index_xinfo(i.name) WHERE cid=-2)\n\
             \x20      OR\n\
             \x20      EXISTS(SELECT cid FROM pragma_table_xinfo(t.name) WHERE hidden=2 INTERSECT \
             \x20SELECT cid FROM pragma_index_info(i.name)))"
                .to_string(),
        );
    }
    if sys {
        terms.push("i.name LIKE 'sqlite__autoindex__%' ESCAPE '_'".to_string());
    } else if !all {
        terms.push("i.name NOT LIKE 'sqlite__%' ESCAPE '_'".to_string());
    }
    if let Some(p) = pattern {
        terms.push(format!("i.name LIKE '%{}%'", p.replace('\'', "''")));
    }
    for (i, t) in terms.iter().enumerate() {
        sql.push_str(if i == 0 { "WHERE " } else { "AND " });
        sql.push_str(t);
        sql.push('\n');
    }
    sql.push_str("ORDER BY 1;\n");
    sql
}

/// The query the pin's `.schema` runs, which its `--debug` shows.
fn schema_sql<S: hipp::Storage>(db: &Connection<S>, sel: &SchemaSel<'_>) -> String {
    let names = databases(db);
    let quoted = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let mut sql = "SELECT shell_complete_sql(sql,1) FROM".to_string();
    for (i, n) in names.iter().enumerate() {
        let schema = if n.eq_ignore_ascii_case("main") {
            "NULL".to_string()
        } else {
            quoted(n)
        };
        sql.push_str(if i == 0 { "(" } else { " UNION ALL " });
        sql.push_str(&format!(
            "SELECT shell_format_schema(shell_add_schema(sql,{schema},name),{}) AS sql, type, \
             tbl_name, name, rowid, {} AS snum, {} as sname FROM \"{}\".sqlite_schema",
            u8::from(sel.indent),
            2 * i + 2,
            quoted(n),
            n.replace('"', "\"\"")
        ));
    }
    if sel.pat.is_some() {
        sql.push_str(
            " UNION ALL SELECT shell_module_schema(name), 'table', name, name, name, 9e+99, \
             'main' FROM pragma_module_list",
        );
    }
    sql.push_str(") WHERE ");
    if let Some(p) = sel.pat {
        sql.push_str(if p.contains('.') {
            "lower(format('%%s.%%s',sname,tbl_name))"
        } else {
            "lower(tbl_name)"
        });
        sql.push_str(&if p.contains(['*', '?', '[']) {
            format!(" GLOB {} AND ", quoted(p))
        } else {
            format!(" LIKE {} ESCAPE '\\' AND ", quoted(p))
        });
    }
    if sel.nosys {
        sql.push_str(" name NOT LIKE 'sqlite__%' ESCAPE '_' AND ");
    }
    sql.push_str("sql IS NOT NULL ORDER BY snum, rowid");
    sql
}

/// How `.dump` writes one table's rows: the column list of its
/// `INSERT`s (with `--preserve-rowids`) and the select that reads them.
async fn dump_rows<S: hipp::Storage>(
    db: &mut Connection<S>,
    name: &[u8],
    sql: &[u8],
    list: &str,
    keep_rowid: bool,
    now: &mode::Mode,
    out: &mut output::Output,
) -> Result<(), String>
where
    S::Error: core::fmt::Debug,
{
    let quoted = format!("\"{}\"", String::from_utf8_lossy(name).replace('"', "\"\""));
    let mut head = dump_name(name);
    let mut select = format!("SELECT {list} FROM {quoted}");
    if keep_rowid {
        // The pin's `--preserve-rowids`: the column list written out,
        // the rowid first (as `rowid`) unless the table has an INTEGER
        // PRIMARY KEY or no rowid; the rowid read through the first of
        // `rowid`, `_rowid_`, `oid` no column is named.
        let mut cols: Vec<(Vec<u8>, Vec<u8>, i64)> = Vec::new();
        let ti = format!("PRAGMA table_xinfo({quoted})");
        if let Ok(mut st) = db.prepare(&ti).await {
            while let Ok(Step::Row) = st.step().await {
                let hidden = st.column_i64(6).unwrap_or(0);
                if hidden == 0 {
                    cols.push((
                        st.column_bytes(1).unwrap_or_default().to_vec(),
                        st.column_bytes(2).unwrap_or_default().to_vec(),
                        st.column_i64(5).unwrap_or(0),
                    ));
                }
            }
        }
        let pks: Vec<&(Vec<u8>, Vec<u8>, i64)> = cols.iter().filter(|c| c.2 > 0).collect();
        let ipk = matches!(pks.as_slice(), [c] if c.1.eq_ignore_ascii_case(b"INTEGER"));
        let lower = sql.to_ascii_lowercase();
        let tail = lower.rsplit(|c| *c == b')').next().unwrap_or(&[]);
        let no_rowid = tail
            .split(|c| !c.is_ascii_alphanumeric() && *c != b'_')
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .windows(2)
            .any(|w| w == [b"without".as_slice(), b"rowid".as_slice()]);
        let alias = ["rowid", "_rowid_", "oid"]
            .into_iter()
            .find(|r| !cols.iter().any(|c| c.0.eq_ignore_ascii_case(r.as_bytes())));
        let mut names: Vec<Vec<u8>> = Vec::new();
        let mut exprs: Vec<String> = Vec::new();
        if !ipk
            && !no_rowid
            && let Some(r) = alias
        {
            names.push(b"rowid".to_vec());
            exprs.push(r.to_string());
        }
        for c in &cols {
            names.push(c.0.clone());
            exprs.push(format!(
                "\"{}\"",
                String::from_utf8_lossy(&c.0).replace('"', "\"\"")
            ));
        }
        head.push(b'(');
        for (i, n) in names.iter().enumerate() {
            if i > 0 {
                head.push(b',');
            }
            head.extend_from_slice(&dump_name(n));
        }
        head.push(b')');
        select = format!("SELECT {} FROM {quoted}", exprs.join(", "));
    }
    let mut st = db.prepare(&select).await.map_err(|e| format!("{e}"))?;
    let mut rows = now.dump(head);
    while let Step::Row = st.step().await.map_err(|e| format!("{e}"))? {
        rows.row(&row_values(&st), out);
    }
    rows.finish(out);
    Ok(())
}

/// The names of the open databases, main's first.
fn databases<S: hipp::Storage>(db: &Connection<S>) -> Vec<String> {
    let mut names = vec!["main".to_string()];
    if db.temp_db().is_some() {
        names.push("temp".to_string());
    }
    names.extend(
        (0..)
            .map_while(|i| db.attached_db(i))
            .map(|(n, _)| String::from_utf8_lossy(n).into_owned()),
    );
    names
}

/// An object's name as the lists show it: `aux.t` outside main.
fn qualified(db: &str, name: &[u8]) -> Vec<u8> {
    match db {
        "main" => name.to_vec(),
        _ => [db.as_bytes(), b".", name].concat(),
    }
}

/// A row's values.
fn row_values<S: hipp::Storage>(st: &hipp::Statement<'_, S>) -> Vec<render::Val> {
    (0..st.column_count())
        .map(|i| render::Val::of(st.column_value(i).unwrap_or(Value::Null)))
        .collect()
}

/// `.dump [OPTIONS] [PATTERN...]` (v0.17: `--data-only`, `--nosys`,
/// `--preserve-rowids`, `--newlines` — which the pin 3.54.1 takes and
/// ignores — and LIKE patterns), byte for byte as the pin writes it.
async fn dump<S: hipp::Storage>(
    db: &mut Connection<S>,
    args: &Args,
    now: &mode::Mode,
    out: &mut output::Output,
) -> Result<(), Fault>
where
    S::Error: core::fmt::Debug,
{
    let (mut data_only, mut nosys, mut rowids) = (false, false, false);
    let mut pats: Vec<&str> = Vec::new();
    for t in &args.words()[1..] {
        match option_name(t) {
            None => pats.push(t),
            Some("data-only") => data_only = true,
            Some("nosys") => nosys = true,
            Some("preserve-rowids") => rowids = true,
            Some(_) => {}
        }
    }
    dump_body(db, &pats, data_only, nosys, rowids, now, out)
        .await
        .or_else(|e| fail(format_args!("Error: {e}")))
}

async fn dump_body<S: hipp::Storage>(
    db: &mut Connection<S>,
    pats: &[&str],
    data_only: bool,
    nosys: bool,
    rowids: bool,
    now: &mode::Mode,
    out: &mut output::Output,
) -> Result<(), String>
where
    S::Error: core::fmt::Debug,
{
    // `.dump PATTERN...` (v0.16 review fix: the argument was
    // ignored): the pin shell's filter — a LIKE on the name, a
    // virtual table bringing its `name_*` shadow tables.
    let filter = if pats.is_empty() {
        "1".to_string()
    } else {
        pats.iter()
            .map(|p| {
                let q = format!("'{}'", p.replace('\'', "''"));
                format!(
                    "name LIKE {q} ESCAPE '\\' OR EXISTS (SELECT 1 FROM sqlite_schema \
                     WHERE name LIKE {q} ESCAPE '\\' AND sql LIKE 'CREATE VIRTUAL TABLE%' \
                     AND substr(o.name, 1, length(name)+1) == (name||'_'))"
                )
            })
            .collect::<Vec<_>>()
            .join(" OR ")
    };
    let mut keep: Vec<Vec<u8>> = Vec::new();
    if let Ok(mut st) = db
        .prepare(&format!(
            "SELECT name FROM main.sqlite_schema AS o WHERE ({filter}) AND type = 'table' AND sql NOT NULL"
        ))
        .await
    {
        while let Ok(Step::Row) = st.step().await {
            if let Some(n) = st.column_bytes(0)
                && !(nosys && n.starts_with(b"sqlite_"))
            {
                keep.push(n.to_vec());
            }
        }
    }
    // Snapshot the catalog first (names as bytes) so the per-table
    // SELECTs can borrow the connection freely. A table with
    // generated columns dumps only the other columns (v0.16), as the
    // oracle shell does: its INSERT ... VALUES replays without them.
    let tables: Vec<(Vec<u8>, Vec<u8>, String)> = db
        .tables()
        .iter()
        .map(|t| {
            let list = if t.generated.iter().any(|g| *g) {
                let cols: Vec<String> = t
                    .columns
                    .iter()
                    .zip(t.generated.iter())
                    .filter(|(_, g)| !**g)
                    .map(|(c, _)| {
                        format!("\"{}\"", String::from_utf8_lossy(c).replace('"', "\"\""))
                    })
                    .collect();
                cols.join(", ")
            } else {
                "*".to_string()
            };
            (t.name.to_vec(), t.sql.to_vec(), list)
        })
        .collect();
    // `sqlite_sequence` (AUTOINCREMENT, v0.16) comes last and replays
    // as `DELETE` + `INSERT`s, as in the oracle shell: the table
    // itself is re-created by the AUTOINCREMENT table's CREATE (its
    // own CREATE is a reserved name).
    let is_seq = |n: &[u8]| n == b"sqlite_sequence";
    // A virtual table (v0.16) replays as its schema row, under `PRAGMA
    // writable_schema=ON`, in schema order among the tables; its
    // shadow tables then take `IF NOT EXISTS`. With `--data-only` its
    // rows are dumped there instead.
    let mut vtabs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut order: Vec<Vec<u8>> = Vec::new();
    if let Ok(mut st) = db
        .prepare("SELECT name, sql FROM main.sqlite_schema WHERE type = 'table' AND sql NOT NULL")
        .await
    {
        while let Ok(Step::Row) = st.step().await {
            if let (Some(n), Some(q)) = (st.column_bytes(0), st.column_bytes(1)) {
                if !keep.iter().any(|k| k == n) {
                    continue;
                }
                if q.len() >= 20 && q[..20].eq_ignore_ascii_case(b"CREATE VIRTUAL TABLE") {
                    vtabs.push((n.to_vec(), q.to_vec()));
                }
                order.push(n.to_vec());
            }
        }
    }
    // The pin shell's header for a script that writes `sqlite_schema`,
    // with the `foreign_keys` line it must precede: replaying it, the
    // shell turns defensive mode off (v0.16 review fix: without it the
    // pin refused the replay). (v0.17 fix: the PRAGMA line is always
    // there; `--data-only` writes neither it nor BEGIN / COMMIT.)
    if !vtabs.is_empty() {
        let _ = out.write_all(
            b"/* WARNING: Script requires that SQLITE_DBCONFIG_DEFENSIVE be disabled */\n",
        );
    }
    if !data_only {
        let _ = out.write_all(b"PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\n");
    }
    let mut writable = false;
    let ordered = tables
        .iter()
        .filter(|t| keep.contains(&t.0))
        .filter(|t| !is_seq(&t.0))
        .chain(
            tables
                .iter()
                .filter(|t| keep.contains(&t.0))
                .filter(|t| is_seq(&t.0)),
        );
    let mut ordered: Vec<&(Vec<u8>, Vec<u8>, String)> = ordered.collect();
    if !vtabs.is_empty() {
        // (Schema order among the tables, `sqlite_sequence` still last:
        // the pin's `ORDER BY tbl_name='sqlite_sequence', rowid`.)
        ordered.sort_by_key(|t| {
            (
                is_seq(&t.0),
                order.iter().position(|n| *n == t.0).unwrap_or(usize::MAX),
            )
        });
    }
    let mut vt_done = 0usize;
    let vtab_line = |vn: &[u8], vq: &[u8]| {
        let lit = |b: &[u8]| String::from_utf8_lossy(b).replace('\'', "''");
        format!(
            "INSERT INTO sqlite_schema(type,name,tbl_name,rootpage,sql)VALUES('table','{}','{}',0,'{}');\n",
            lit(vn),
            lit(vn),
            lit(vq)
        )
    };
    for (name, sql, list) in ordered {
        // The virtual tables created before this table (all of them
        // before `sqlite_sequence`, which comes last).
        let at = match order.iter().position(|n| n == name) {
            Some(p) if !is_seq(name) => p,
            _ => usize::MAX,
        };
        while let Some((vn, vq)) = vtabs.get(vt_done) {
            if order.iter().position(|n| n == vn).unwrap_or(usize::MAX) > at {
                break;
            }
            if data_only {
                dump_rows(db, vn, vq, "*", rowids, now, out).await?;
            } else {
                if !writable {
                    let _ = out.write_all(b"PRAGMA writable_schema=ON;\n");
                    writable = true;
                }
                let _ = out.write_all(vtab_line(vn, vq).as_bytes());
            }
            vt_done += 1;
        }
        if is_seq(name) {
            // (v0.17 fix: the pin re-creates it first.)
            if !writable {
                let _ = out.write_all(b"PRAGMA writable_schema=ON;\n");
                writable = true;
            }
            let _ = out.write_all(
                b"CREATE TABLE IF NOT EXISTS sqlite_sequence(name,seq);\n\
                  DELETE FROM sqlite_sequence;\n",
            );
        } else if name.starts_with(b"sqlite_stat") && name.len() == 12 {
            // (v0.17 fix: ANALYZE's tables replay their rows.)
            if !data_only {
                let _ = out.write_all(b"ANALYZE sqlite_schema;\n");
            }
        } else if name.starts_with(b"sqlite_") {
            continue;
        } else if data_only {
        } else if sql.starts_with(b"CREATE TABLE \"") || sql.starts_with(b"CREATE TABLE '") {
            let _ = out.write_all(b"CREATE TABLE IF NOT EXISTS ");
            let _ = out.write_all(&sql[13..]);
            let _ = out.write_all(b";\n");
        } else {
            let _ = out.write_all(sql);
            let _ = out.write_all(b";\n");
        }
        dump_rows(db, name, sql, list, rowids, now, out).await?;
    }
    for (vn, vq) in vtabs.iter().skip(vt_done) {
        if data_only {
            dump_rows(db, vn, vq, "*", rowids, now, out).await?;
            continue;
        }
        if !writable {
            let _ = out.write_all(b"PRAGMA writable_schema=ON;\n");
            writable = true;
        }
        let _ = out.write_all(vtab_line(vn, vq).as_bytes());
    }
    // Non-table schema objects follow all table data, in the oracle
    // shell's .dump order (`ORDER BY type COLLATE NOCASE DESC`):
    // views, then triggers (v0.16: after the data, so replaying it
    // fires none), then explicit indexes, each in schema order. A
    // text holding `--` ends with its `;` on a line of its own, as
    // there.
    if !data_only {
        let mut objs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        if let Ok(mut st) = db
            .prepare(&format!(
                "SELECT type, sql FROM main.sqlite_schema AS o WHERE ({filter}) AND sql NOT NULL"
            ))
            .await
        {
            while let Ok(Step::Row) = st.step().await {
                if let (Some(t), Some(q)) = (st.column_bytes(0), st.column_bytes(1)) {
                    objs.push((t.to_vec(), q.to_vec()));
                }
            }
        }
        for ty in [&b"view"[..], b"trigger", b"index"] {
            for (t, sql) in objs.iter() {
                if !t.eq_ignore_ascii_case(ty) {
                    continue;
                }
                let _ = out.write_all(&complete_sql(sql));
                let comment = sql.windows(2).any(|w| w == b"--");
                let _ = out.write_all(if comment { b"\n;\n" } else { b";\n" });
            }
        }
    }
    // Last, as the pin shell writes it.
    if writable {
        let _ = out.write_all(b"PRAGMA writable_schema=OFF;\n");
    }
    if !data_only {
        let _ = out.write_all(b"COMMIT;\n");
    }
    Ok(())
}

/// Whether `sql` holds nothing but blanks and comments (the pin
/// shell's `_all_whitespace`: such input is skipped, `;` is not).
fn no_sql(sql: &str) -> bool {
    let mut rest = sql;
    loop {
        rest = rest.trim_start();
        if let Some(r) = rest.strip_prefix("--") {
            rest = r.find('\n').map_or("", |i| &r[i..]);
        } else if let Some(r) = rest.strip_prefix("/*") {
            rest = r.find("*/").map_or("", |i| &r[i + 2..]);
        } else {
            return rest.is_empty();
        }
    }
}

/// `-version` (v0.17): the pin's `VERSION DATE TIME SOURCE-ID
/// (NN-bit)` with hipp's name and version in the source id's place —
/// the first word, the SQLite version hipp is pinned to, stays the
/// pin's, so tools that read it see 3.54.1.
fn version_line() -> String {
    format!("{} ({}-bit)", version_line_long(), usize::BITS)
}

/// The pin's `VERSION SOURCE-ID` (`.version`'s first line after
/// `SQLite `), with hipp's name and version in the source id's hash.
pub fn version_line_long() -> String {
    format!(
        "3.54.1 2026-10-16 14:45:20 hipp-{}",
        env!("CARGO_PKG_VERSION")
    )
}

fn main() -> ExitCode {
    // Run on a thread with the stack `cli_config` needs (in place
    // if the host cannot make one).
    match std::thread::Builder::new()
        .stack_size(STACK_BYTES)
        .spawn(run)
    {
        Ok(h) => h.join().unwrap_or(ExitCode::FAILURE),
        Err(_) => run(),
    }
}

/// Run the command line: `main`'s work.
fn run() -> ExitCode {
    // (An argument that is not UTF-8 is read as `Args` reads one.)
    let argv: Vec<String> = std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    ExitCode::from(options::run(&argv))
}
