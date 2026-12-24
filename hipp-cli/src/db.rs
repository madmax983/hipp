//! The shell's databases: opening one the way `.open` and the command
//! line ask for, and running the SQL its own commands are made of
//! (v0.17, #65).

use hipp::storage::block_on;
use hipp::{Connection, FileStorage, MemStorage, OwnedValue, Step, Storage, Value};

use crate::lazy::LazyFile;
use crate::render::Val;
use crate::store::Store;

/// The open database: a file or one in memory.
pub struct Db {
    pub conn: Connection<Store>,
}

/// How a database is opened (the pin's `openMode` and `openFlags`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// `--readonly`: nothing is written to the file.
    pub read_only: bool,
    /// `--ifexists`: a missing file is an error.
    pub existing: bool,
    /// `--nofollow`: a symbolic link is an error.
    pub no_follow: bool,
    /// `--deserialize`: the file is read into memory.
    pub in_memory: bool,
}

/// An SQL error of the shell's own statements: the extended result code
/// and the message.
#[derive(Debug)]
pub struct DbError {
    pub code: i32,
    pub message: String,
}

/// The pin's message for a file it cannot open.
pub const CANNOT_OPEN: &str = "unable to open database file";

/// A database's name read as a URI (`sqlite3ParseUri`), or as a plain
/// file name when it does not start with `file:`.
pub struct Uri {
    pub path: String,
    /// `mode=`: `ro`, `rw`, `rwc` or `memory`.
    pub mode: Option<String>,
}

pub fn uri(name: &str) -> Result<Uri, String> {
    let Some(rest) = name.strip_prefix("file:") else {
        return Ok(Uri {
            path: name.to_string(),
            mode: None,
        });
    };
    let mut rest = rest.split('#').next().unwrap_or("");
    if let Some(r) = rest.strip_prefix("//") {
        let host = r.find('/').unwrap_or(r.len());
        if !matches!(&r[..host], "" | "localhost") {
            return Err(format!("invalid uri authority: {}", &r[..host]));
        }
        rest = &r[host..];
    }
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut mode = None;
    for (key, value) in query.split('&').filter_map(|p| p.split_once('=')) {
        let value = unescape(value);
        match unescape(key).as_str() {
            "vfs" if value != "unix" => return Err(format!("no such vfs: {value}")),
            "mode" => {
                if !matches!(value.as_str(), "ro" | "rw" | "rwc" | "memory") {
                    return Err(format!("no such access mode: {value}"));
                }
                mode = Some(value);
            }
            _ => {}
        }
    }
    Ok(Uri {
        path: unescape(path),
        mode,
    })
}

/// Resolve a URI's `%XX` escapes; `%00` ends the text.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |i: usize| b.get(i).and_then(|c| char::from(*c).to_digit(16));
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(&c) = b.get(i) {
        i += 1;
        if c == b'%'
            && let (Some(h), Some(l)) = (hex(i), hex(i + 1))
        {
            i += 2;
            match h << 4 | l {
                0 => break,
                v => out.push(v as u8),
            }
        } else {
            out.push(c);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A new database in memory holding `image`.
pub fn from_image(image: Vec<u8>) -> Result<Db, String> {
    connect(memory(image, false))
}

fn memory(image: Vec<u8>, read_only: bool) -> Store {
    let mem = MemStorage::memory_db();
    mem.set_snapshot(image);
    Store::Mem(mem, read_only)
}

fn connect(store: Store) -> Result<Db, String> {
    block_on(async {
        let mut conn = Connection::open(store, crate::cli_config())
            .await
            .map_err(|e| format!("{e}"))?;
        // (The pin's shell opens every database so.)
        conn.set_trusted_schema(false);
        Ok(Db { conn })
    })
}

/// Open the database `name` names: a file, a temporary one for an empty
/// name, or a new one in memory for `:memory:`.
pub fn open(name: &str, how: Options) -> Result<Db, String> {
    connect(open_file(&uri(name)?, how)?)
}

/// The storage a name stands for (`open`, and `ATTACH`).
pub fn open_file(uri: &Uri, mut how: Options) -> Result<Store, String> {
    let path = uri.path.as_str();
    match uri.mode.as_deref() {
        Some("memory") => return Ok(memory(Vec::new(), how.read_only)),
        Some("ro") => how.read_only = true,
        Some("rw") if !how.read_only => how.existing = true,
        Some(mode @ ("rwc" | "rw")) if how.read_only || how.existing => {
            return Err(format!("access mode not allowed: {mode}"));
        }
        _ => {}
    }
    if path == ":memory:" {
        return Ok(memory(Vec::new(), how.read_only));
    }
    let file = std::path::Path::new(path);
    if how.in_memory {
        // (A file that cannot be read leaves the database empty.)
        return Ok(memory(std::fs::read(file).unwrap_or_default(), false));
    }
    let missing = !path.is_empty() && !file.exists();
    if missing && (how.existing || how.read_only)
        || how.no_follow && file.is_symlink()
        || file.is_dir()
    {
        return Err(CANNOT_OPEN.to_string());
    }
    let fs = if path.is_empty() {
        FileStorage::anonymous(false)
    } else if how.read_only {
        FileStorage::open_read_only(file)
    } else {
        // (A file it may not write to, the pin opens to read.)
        FileStorage::open(file).or_else(|e| {
            if missing {
                return Err(e);
            }
            FileStorage::open_read_only(file)
        })
    };
    fs.map(|fs| Store::File(LazyFile::new(fs, how.read_only)))
        .map_err(|_| CANNOT_OPEN.to_string())
}

impl Db {
    /// Close the database as the oracle shell does at exit and on
    /// `.open` (v0.16): in WAL mode the log is checkpointed and the
    /// `-wal` file removed (`Connection::close`).
    pub fn close(self) -> Result<(), String> {
        block_on(async { self.conn.close().await.map_err(|e| format!("{e}")) })
    }

    /// Whether it was opened `--readonly`.
    pub fn is_read_only(&self) -> bool {
        self.conn.storage().read_only()
    }

    pub fn in_transaction(&self) -> bool {
        self.conn.in_explicit_transaction()
    }

    /// Run one statement, `params` bound to `?1` and on, giving `each`
    /// its rows until it returns false. The number of columns.
    pub fn each(
        &mut self,
        sql: &str,
        params: &[Val],
        each: &mut dyn FnMut(Vec<Val>) -> bool,
    ) -> Result<usize, DbError> {
        block_on(run(&mut self.conn, sql, params, each))
    }

    pub fn rows(&mut self, sql: &str, params: &[Val]) -> Result<Vec<Vec<Val>>, DbError> {
        let mut out = Vec::new();
        self.each(sql, params, &mut |r| {
            out.push(r);
            true
        })?;
        Ok(out)
    }

    /// The first column of the first row, if it is an integer.
    pub fn int(&mut self, sql: &str, params: &[Val]) -> i64 {
        let mut n = 0;
        let _ = self.each(sql, params, &mut |r| {
            if let Some(Val::Int(i)) = r.first() {
                n = *i;
            }
            false
        });
        n
    }

    pub fn exec(&mut self, sql: &str) -> Result<(), DbError> {
        self.each(sql, &[], &mut |_| true).map(|_| ())
    }

    /// Run one statement once for each row `next` gives, bound to its
    /// parameters. `failed` hears of each row that fails and says
    /// whether to go on. `Err`: the statement does not prepare.
    pub fn for_rows(
        &mut self,
        sql: &str,
        next: &mut dyn FnMut() -> Option<Vec<Val>>,
        failed: &mut dyn FnMut(DbError) -> bool,
    ) -> Result<(), DbError> {
        block_on(run_rows(&mut self.conn, sql, next, failed))
    }

    /// The bytes of a database's file (`Connection::backup_image`).
    pub fn image(&mut self, schema: &str) -> Result<Vec<u8>, DbError> {
        block_on(async {
            match self.conn.backup_image(schema.as_bytes()).await {
                Ok(b) => Ok(b.as_slice().to_vec()),
                Err(e) => Err(copy_error(&e, schema, "database is locked")),
            }
        })
    }

    /// Replace a database (`Connection::restore_image`).
    pub fn restore(&mut self, schema: &str, image: &[u8]) -> Result<(), DbError> {
        if self.is_read_only() {
            return Err(DbError {
                code: 8,
                message: "attempt to write a readonly database".to_string(),
            });
        }
        block_on(async {
            self.conn
                .restore_image(schema.as_bytes(), image)
                .await
                .map_err(|e| copy_error(&e, schema, "destination database is in use"))
        })
    }
}

/// The pin's message for a failed backup step.
fn copy_error<E>(e: &hipp::Error<E>, schema: &str, busy: &str) -> DbError
where
    hipp::Error<E>: std::fmt::Display,
{
    let message = match e {
        hipp::Error::OperationInFlight => busy.to_string(),
        hipp::Error::Schema {
            kind: hipp::SchemaKind::UnknownDatabase,
        } => format!("unknown database {schema}"),
        e => e.to_string(),
    };
    DbError {
        code: e.result_code().get(),
        message,
    }
}

fn error<S: hipp::Storage>(c: &Connection<S>, e: &hipp::Error<S::Error>) -> DbError
where
    S::Error: core::fmt::Debug,
{
    DbError {
        code: e.result_code().get(),
        message: crate::err_msg(c, crate::Phase::Step, e, ""),
    }
}

fn row<S: hipp::Storage>(st: &hipp::Statement<'_, S>) -> Vec<Val> {
    (0..st.column_count())
        .map(|i| Val::of(st.column_value(i).unwrap_or(Value::Null)))
        .collect()
}

async fn run<S: hipp::Storage>(
    c: &mut Connection<S>,
    sql: &str,
    params: &[Val],
    each: &mut dyn FnMut(Vec<Val>) -> bool,
) -> Result<usize, DbError>
where
    S::Error: core::fmt::Debug,
{
    let done = async {
        let mut st = c.prepare(sql).await?;
        for (i, p) in params.iter().enumerate() {
            st.bind_value(i + 1, p.as_value())?;
        }
        while st.step().await? == Step::Row {
            if !each(row(&st)) {
                break;
            }
        }
        Ok(st.column_count())
    }
    .await;
    done.map_err(|e| error(c, &e))
}

async fn run_rows<S: hipp::Storage>(
    c: &mut Connection<S>,
    sql: &str,
    next: &mut dyn FnMut() -> Option<Vec<Val>>,
    failed: &mut dyn FnMut(DbError) -> bool,
) -> Result<(), DbError>
where
    S::Error: core::fmt::Debug,
{
    loop {
        // (A failed row's message is the connection's, which the
        // statement borrows: it is prepared again after one.)
        let r = {
            let mut st = match c.prepare(sql).await {
                Ok(st) => st,
                Err(e) => return Err(error(c, &e)),
            };
            loop {
                let Some(vals) = next() else {
                    return Ok(());
                };
                st.reset();
                let r = async {
                    for (i, v) in vals.iter().enumerate() {
                        st.bind_value(i + 1, v.as_value())?;
                    }
                    while st.step().await? == Step::Row {}
                    Ok(())
                }
                .await;
                if let Err(e) = r {
                    break e;
                }
            }
        };
        if !failed(error(c, &r)) {
            return Ok(());
        }
    }
}

/// A value to bind.
pub fn text(s: &str) -> Val {
    Val::Text(s.as_bytes().to_vec())
}

impl From<OwnedValue> for Val {
    fn from(v: OwnedValue) -> Val {
        Val::of(v.as_value())
    }
}

/// `s` as an SQL name in double quotes.
pub fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}
