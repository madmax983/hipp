//! ATTACH / DETACH and statements across several databases (v0.16,
//! `attach`).
//!
//! Each attached database is a `Connection` of its own, of the main
//! connection's storage type, owned by the main one
//! (`Connection::attached`) — the TEMP database's model (`session::
//! temp`) generalised to N databases. Its storage comes from
//! `Connection::set_attach_hook` or, without a hook, from
//! `Storage::open_attached` (`FileStorage` opens files; `MemStorage`
//! makes `:memory:` and temporary databases).
//!
//! Statements are routed before they are planned (`route_attach`),
//! by the pin's name resolution: a schema-qualified name (`aux.t`)
//! is that database's; an unqualified one is the TEMP database's
//! object of the name first, then main's, then each attached
//! database's in attach order.
//!
//! - A statement whose names all live in one attached database runs
//!   there, with that database's qualifiers cut from its text (the
//!   attached connection is its own `main`): DDL, ALTER TABLE,
//!   DROP, VACUUM, REINDEX, ANALYZE, `PRAGMA aux.x`, writes and
//!   queries alike, with that database's indexes, views, triggers and
//!   foreign keys.
//! - A write of an attached table that reads other databases runs on
//!   the attached database too; the tables it reads elsewhere are
//!   handed to it as external sources (`ExtTab`): their columns at
//!   prepare, their rows (read in rowid order from their own
//!   database) when the statement runs. Nothing the statement does can
//!   change those databases (a trigger or foreign-key action stays in
//!   its own database), so the rows read at the start are the rows.
//!   v0.17: an unqualified name of another database that the
//!   statement also names in its own gets that database's qualifier
//!   in the handed-over text, and a three-part name of another
//!   database reaches its external source by that database's name
//!   (`SourceDesc::dbname`). A write of a TEMP table that reads main
//!   or attached tables runs on the TEMP database the same way
//!   (`TEMP_DB`).
//! - Any other statement naming an attached object (a query or a
//!   write of main reading attached tables) runs on main, where
//!   `ext_source` makes each attached table such a source, read from
//!   its database when the statement scans it; an attached database's
//!   view is expanded there with its names bound to its own database
//!   (`Expander::att_source`, v0.17). v0.17 (`expr_index`): such a
//!   rowid table (and a TEMP one) is planned with its own database's
//!   catalog (`Connection::owner`, `xindex::Own`) and its access
//!   paths read that database's B-trees through its own pager
//!   (`pager_of`), so main seeks into it as into its own tables.
//!   A statement that runs on an attached or the TEMP database reads
//!   the others' tables the same way with `attach_index` (they are
//!   lent to it: `session::far`), and whole, beforehand, without.
//! - An unqualified `PRAGMA integrity_check` / `quick_check` checks
//!   main, the TEMP database and each attached database in turn under
//!   one error limit (`Statement::integrity_rest`, v0.17).
//!   `pragma_integrity_check` / `pragma_quick_check` (v0.17, with
//!   `vtab`) are the pin's pragma virtual tables over the same check
//!   (`Statement::integrity_tvf`); a statement reading one runs on main.
//! - v0.17: a write of an attached or TEMP table reading another
//!   database's view gets the view written in as a common table
//!   expression, its names bound to its own database
//!   (`Connection::expand_views`), and is routed again; so does
//!   CREATE TABLE ... AS, and a statement reading TEMP views beside
//!   attached tables. A CTE of the statement hides only unqualified
//!   names in its scope (`temp::Cte`); a view of its name is written
//!   in under another one (`cte_name`, `read_cte`). A WITHOUT ROWID
//!   table of another database is planned and read like a rowid one.
//! - BEGIN / COMMIT / ROLLBACK / SAVEPOINT / RELEASE / ROLLBACK TO
//!   apply to every database (a database attached inside a
//!   transaction joins it). A COMMIT that wrote more than one
//!   rollback-journal database is made atomic by the pin's
//!   super-journal (`commit_all`; `Pager::commit_phase_one`).

#[cfg(feature = "attach_index")]
use super::far::FAR;
use super::far::{Lent, Target};
use super::temp::{
    Cte, Kind, Rows, apply_cuts, ast_names, is_cte, names_cte, table_rows, tok_index,
};
use super::*;
use crate::error::{Nm, Qn, says};
use crate::record::{Affinity, Coll};
use crate::sql::lexer::{Tok, Token};
use crate::storage::{AttachTarget, SidecarFile};

/// The pin's `SQLITE_MAX_ATTACHED`.
pub(super) const MAX_ATTACHED: usize = 10;

/// The connection's ATTACH storage hook (`Connection::set_attach_hook`).
pub(super) type AttachHook<S> = Box<dyn FnMut(AttachTarget<'_>) -> Option<S>>;

/// A boxed future (an attached database is a `Connection` too, so
/// calls into it recurse at the type level).
pub(super) type Boxed<'x, T> = core::pin::Pin<Box<dyn core::future::Future<Output = T> + 'x>>;

/// One attached database.
pub(super) struct Attached<S: Storage> {
    /// Its name as `ATTACH ... AS` gave it (compared without case).
    pub(super) name: AVec<u8>,
    pub(super) conn: Box<Connection<S>>,
    /// The open transaction has read or written it (DETACH's
    /// "database is locked").
    pub(super) used: core::cell::Cell<bool>,
}

/// A table of another database that the current statement reads
/// (`Connection::ext`): what its FROM name was, where it lives, its
/// columns, and — once read — its rows.
pub(super) struct ExtTab {
    /// The FROM name's schema as written (`None`: unqualified).
    pub(super) schema: Option<AVec<u8>>,
    pub(super) name: AVec<u8>,
    /// Its database in the main connection's numbering: 0 main,
    /// 1 temp, 2 + i attached database i.
    pub(super) db: u8,
    cols: AVec<(AVec<u8>, Affinity)>,
    decls: AVec<AVec<u8>>,
    colls: AVec<Coll>,
    rowid_alias: Option<usize>,
    has_rowid: bool,
    pub(super) rows: Option<Rows>,
    /// Its database's name (`main`, `temp` or the attached name): a
    /// three-part name reaches it by that on the database it is
    /// handed to (v0.17).
    dbname: AVec<u8>,
    /// Its rows go into the table written under their own rowids (v0.17,
    /// `Statement::kept_att`).
    pub(super) keep: bool,
    /// No foreign key is checked for them (`xfer::Rowwise::Free`).
    #[cfg(feature = "foreign_keys")]
    pub(super) free: bool,
}

/// A table the main connection hands an attached database's
/// statement (`OnRoute::ext`).
#[derive(Clone)]
pub(super) struct ExtReq {
    pub(super) schema: Option<AVec<u8>>,
    pub(super) name: AVec<u8>,
    pub(super) db: u8,
    /// `ExtTab::keep`, `ExtTab::free`.
    keep: bool,
    #[cfg(feature = "foreign_keys")]
    free: bool,
    /// The query main computes it with (`vtab_db`: a virtual table's
    /// rows, or a fed INSERT's); empty for a table read as it is.
    #[cfg(feature = "vtab_db")]
    pub(super) sql: AVec<u8>,
}

#[cfg(all(feature = "attach_index", feature = "temp_triggers"))]
impl ExtReq {
    /// The request of `e`, a table read as it is.
    pub(super) fn of(e: &ExtTab) -> Self {
        ExtReq {
            schema: e.schema.clone(),
            name: e.name.clone(),
            db: e.db,
            keep: e.keep,
            #[cfg(feature = "foreign_keys")]
            free: e.free,
            #[cfg(feature = "vtab_db")]
            sql: AVec::new(),
        }
    }
}

#[cfg(feature = "vtab_db")]
impl ExtReq {
    /// Whether main computes its rows (`Connection::feed_tabs`).
    pub(super) fn is_fed(&self) -> bool {
        !self.sql.is_empty()
    }

    /// The source `name` of database `db` whose rows are `sql`'s.
    pub(super) fn fed(schema: Option<AVec<u8>>, name: AVec<u8>, db: u8, sql: AVec<u8>) -> Self {
        ExtReq {
            schema,
            name,
            db,
            keep: false,
            #[cfg(feature = "foreign_keys")]
            free: false,
            sql,
        }
    }
}

#[cfg(feature = "vtab_db")]
impl ExtTab {
    /// `r`'s source (`Connection::feed_tabs`), of database `dbname`.
    pub(super) fn fed(
        r: &ExtReq,
        dbname: AVec<u8>,
        cols: AVec<(AVec<u8>, Affinity)>,
        decls: AVec<AVec<u8>>,
        rows: Option<Rows>,
    ) -> Self {
        ExtTab {
            schema: r.schema.clone(),
            name: r.name.clone(),
            db: r.db,
            decls,
            colls: cols.iter().map(|_| Coll::Binary).collect(),
            cols,
            rowid_alias: None,
            has_rowid: true,
            rows,
            dbname,
            keep: false,
            #[cfg(feature = "foreign_keys")]
            free: false,
        }
    }
}

/// A statement that runs on attached database `db`, as `sql`.
pub(super) struct OnRoute {
    db: usize,
    sql: AVec<u8>,
    ext: AVec<ExtReq>,
    /// Running it inside a transaction locks the database against
    /// DETACH (`Attached::used`): `false` for the pragmas the pin
    /// answers without reading the file (`PRAGMA aux.page_size`, ...).
    lock: bool,
    /// A whole table copied into another (v0.17; `session::xfer`).
    #[cfg(feature = "indexes")]
    whole: Option<super::xfer::Whole>,
}

/// Where `route_attach` sends a statement that involves an attached
/// database.
pub(super) enum AttRoute {
    /// On main, as written, without the TEMP router (main reads the
    /// attached tables itself).
    Main,
    /// Through the TEMP machinery (a temp write fed from main).
    Temp(super::temp::Route),
    /// On an attached database.
    On(Box<OnRoute>),
    /// Nothing to do (`DROP TABLE IF EXISTS nosuch.t`).
    Nothing,
}

/// The views `expand_views` writes in.
struct Views<'a> {
    /// Database, name and CTE text, in the order they are written.
    list: AVec<(Loc, AVec<u8>, AVec<u8>)>,
    /// The statement's own CTEs.
    user: &'a [Cte],
    /// Each CTE is named apart (`cte_name`), and read by that name
    /// under the view's as its alias: a view's own name means
    /// something else somewhere in the statement.
    apart: bool,
    /// Found while `apart` is off: it is needed.
    clash: bool,
}

/// The CTE name of view `n` of database `loc`, quoted.
fn cte_name(loc: Loc, n: &[u8], apart: bool) -> AVec<u8> {
    let mut v = copy_vec(n);
    if apart {
        // (At most 10 databases are attached.)
        let k = match loc {
            Loc::Main => 0,
            Loc::Temp => 1,
            Loc::Att(j) => u8::try_from(j).unwrap_or(0).saturating_add(2),
            Loc::Nowhere => b' ',
        };
        v.push(b'#');
        v.push(k.saturating_add(b'0'));
    }
    super::alter::quoted(v.as_slice())
}

/// The edit of `src` that reads view `n` of `loc`, named by token `i`
/// of `t` (its qualifier's token `sk`), through its CTE: its qualifier
/// goes; named apart, the CTE's name takes its place, with the view's
/// as its alias where it has none.
fn read_cte(
    src: &[u8],
    t: &[Token],
    (i, sk): (usize, Option<usize>),
    (loc, n): (Loc, &[u8]),
    apart: bool,
    arena: &Arena,
) -> Option<(usize, usize, AVec<u8>)> {
    let at = t.get(i)?.offset;
    let from = match sk {
        Some(k) => t.get(k)?.offset,
        None => at,
    };
    if !apart {
        return Some((from, at, AVec::new()));
    }
    let mut w = cte_name(loc, n, true);
    // (`x IN v` takes no alias.)
    let before = sk.unwrap_or(i).checked_sub(1).and_then(|k| t.get(k));
    let in_op = matches!(before.map(|x| x.tok), Some(Tok::Ident(h, false))
        if eq_ci(handle_bytes(arena, h), b"IN"));
    if !in_op && !crate::sql::parser::alias_at(t, i + 1, arena) {
        w.extend_from_slice(b" AS ");
        w.extend_from_slice(super::alter::quoted(n).as_slice());
    }
    Some((from, super::temp::token_end(src, at), w))
}

/// A planned statement of an attached database (`Plan::Att`).
pub(super) struct AttPlan {
    pub(super) db: usize,
    pub(super) sql: AVec<u8>,
    pub(super) width: usize,
    pub(super) ext: AVec<ExtReq>,
    /// `OnRoute::lock`.
    lock: bool,
    /// A whole table copied into another (v0.17; `session::xfer`).
    #[cfg(feature = "indexes")]
    whole: Option<super::xfer::Whole>,
}

#[cfg(feature = "temp_triggers")]
impl AttPlan {
    pub(super) fn db(&self) -> usize {
        self.db
    }
    pub(super) fn sql(&self) -> &[u8] {
        self.sql.as_slice()
    }
}

/// A planned ATTACH (`file: Some`) or DETACH (`Plan::Attach`).
pub(super) struct AttachPlan {
    file: Option<RExpr>,
    name: RExpr,
    key: Option<RExpr>,
}

/// Where a name lives.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Loc {
    Main,
    Temp,
    Att(usize),
    /// In no database: it binds where the statement runs.
    Nowhere,
}

/// `loc` in main's numbering (`SourcePlan` / `ExtTab::db`: 0 main, 1
/// temp, 2 + i attached database i; main for `Nowhere`).
#[cfg(feature = "vtab_db")]
fn db_index(loc: Loc) -> usize {
    match loc {
        Loc::Main | Loc::Nowhere => 0,
        Loc::Temp => 1,
        Loc::Att(i) => i + 2,
    }
}

#[cfg(feature = "vtab_db")]
impl<S: Storage> Connection<S> {
    /// The database (main's numbering) `schema`.`name` is in, main for
    /// one found nowhere; `None` for an unknown `schema`.
    pub(super) fn db_of(&self, schema: Option<&[u8]>, name: &[u8]) -> Option<usize> {
        self.locate(schema, name, false).ok().map(db_index)
    }
}

/// One table / view / index name of a statement.
struct Ref {
    loc: Loc,
    /// Its token, and its schema qualifier's token.
    tok: Option<usize>,
    schema_tok: Option<usize>,
    name: AVec<u8>,
    schema: Option<AVec<u8>>,
}

/// Whether a FROM / target name of `ast` (parsed with tokens `t`) is
/// qualified with a schema other than `own` — the pin's `DbFixer`
/// rule for a view or trigger stored in database `own`. Table-valued
/// functions count (`main.pragma_table_info(...)`); a column's
/// qualifiers (`aux.t.c`) do not, as on the pin.
/// (The other schema is returned, as the message names it.)
fn foreign_names<'a>(ast: &Ast, t: &[Token], arena: &'a Arena, own: &[u8]) -> Option<&'a [u8]> {
    let mut names = AVec::new();
    let mut ctes = AVec::new();
    let _ = ast_names(ast, &mut names, &mut ctes);
    let mut placed: AVec<usize> = AVec::new();
    for (h, kind) in names.iter() {
        if *kind == Kind::Qual {
            continue;
        }
        let n = handle_bytes(arena, *h);
        // A name the parser copied (`x IN aux.t`) is found by its
        // text among the qualified names not yet placed.
        let i = tok_index(t, *h).or_else(|| {
            (0..t.len()).find(|&k| {
                ident(t, k, arena).is_some_and(|y| eq_ci(y, n))
                    && schema_tok(t, k).is_some()
                    && !placed.as_slice().contains(&k)
            })
        });
        if let Some(i) = i {
            placed.push(i);
        }
        let q = i
            .and_then(|i| schema_tok(t, i))
            .and_then(|k| ident(t, k, arena))
            .filter(|q| !eq_ci(q, own));
        if q.is_some() {
            return q;
        }
    }
    None
}

/// The pin's `sqlite3FixSrcList` error: a `what` (view, trigger) named
/// `name` reads database `q`.
#[inline(always)]
fn cross_ref<E>(arena: &Arena, what: &str, name: crate::arena::ABytes, q: &[u8]) -> Error<E> {
    let n = handle_bytes(arena, name);
    says!(
        @at n;
        arena,
        CrossDatabaseReference,
        "{what} {} cannot reference objects in database {}",
        Nm(n),
        Nm(q)
    )
}

/// Whether trigger `ct`'s WHEN clause or a statement of its body
/// (`src` is the CREATE TRIGGER text) names an object of a database
/// other than `own` (`foreign_names`). A part that does not parse is
/// left to the statement's own parse to report.
#[cfg(feature = "triggers")]
fn trigger_reaches<'a, E>(
    ct: &crate::sql::ast::CreateTrigger,
    src: &[u8],
    arena: &'a Arena,
    lim: crate::sql::parser::Limits,
    own: &[u8],
) -> Option<&'a [u8]> {
    let mut parts: AVec<AVec<u8>> = AVec::new();
    if let Some((a, b)) = ct.when {
        let mut w = copy_vec(b"SELECT 1 WHERE ");
        w.extend_from_slice(src.get(a..b).unwrap_or_default());
        parts.push(w);
    }
    for &(a, b) in ct.steps.iter() {
        parts.push(copy_vec(src.get(a..b).unwrap_or_default()));
    }
    parts.iter().find_map(|p| {
        crate::sql::parser::parse_trigger_step_tokens::<E>(p.as_slice(), arena, lim)
            .ok()
            .and_then(|(ast, toks)| foreign_names(&ast, toks.as_slice(), arena, own))
    })
}

/// The schema qualifier's token before name token `i` (`aux` of
/// `aux.t`): an identifier, then a dot, with no dot before it.
pub(super) fn schema_tok(t: &[Token], i: usize) -> Option<usize> {
    let dot = i.checked_sub(1)?;
    if t.get(dot)?.tok != Tok::Dot {
        return None;
    }
    let k = dot.checked_sub(1)?;
    match t.get(k)?.tok {
        Tok::Ident(..) => Some(k),
        _ => None,
    }
}

/// `src` with each `(a, b, with)` edit applied: bytes `a..b` replaced
/// by `with` (an insertion when `a == b`).
fn edit(src: &[u8], edits: &mut AVec<(usize, usize, AVec<u8>)>) -> AVec<u8> {
    crate::arena::sort_by(edits.as_mut_slice(), &mut |a, b| a.0.cmp(&b.0));
    let mut out = AVec::new();
    let mut pos = 0usize;
    for (a, b, w) in edits.iter() {
        if *a < pos || *b > src.len() {
            continue;
        }
        out.extend_from_slice(src.get(pos..*a).unwrap_or_default());
        out.extend_from_slice(w.as_slice());
        pos = *b;
    }
    out.extend_from_slice(src.get(pos..).unwrap_or_default());
    out
}

/// `o` as a list of none or one.
fn opt_vec(o: Option<usize>) -> AVec<usize> {
    let mut v = AVec::new();
    if let Some(x) = o {
        v.push(x);
    }
    v
}

/// The text of identifier token `i`.
pub(super) fn ident<'a>(t: &[Token], i: usize, arena: &'a Arena) -> Option<&'a [u8]> {
    match t.get(i)?.tok {
        Tok::Ident(h, _) => Some(handle_bytes(arena, h)),
        _ => None,
    }
}

/// The value's text, as the pin's `sqlite3_value_text` gives an ATTACH
/// operand: NULL is empty.
pub(super) fn value_text(v: &OwnedValue) -> AVec<u8> {
    let mut out = AVec::new();
    match v {
        OwnedValue::Null => {}
        OwnedValue::Integer(i) => super::pragma::dec(*i, &mut out),
        OwnedValue::Real(f) => crate::record::render_real(*f, &mut out),
        OwnedValue::Text(b) | OwnedValue::Blob(b) => out.extend_from_slice(b.as_slice()),
    }
    out
}

/// A table's columns as an external source, from its own database's
/// catalog: `None` when it has no table (or schema table) of the name.
fn table_meta<T: Storage>(c: &Connection<T>, name: &[u8]) -> Option<ExtTab> {
    let ca = &c.catalog_arena;
    let t = c.catalog.find_readable(ca, name)?;
    let mut cols = AVec::new();
    let mut decls = AVec::new();
    for col in t.columns.iter() {
        cols.push((copy_vec(handle_bytes(ca, col.name)), col.affinity));
        decls.push(copy_vec(handle_bytes(ca, col.decl)));
    }
    Some(ExtTab {
        schema: None,
        name: copy_vec(name),
        db: 0,
        cols,
        decls,
        colls: super::table_colls(t),
        rowid_alias: t.rowid_alias,
        has_rowid: t.has_rowid(),
        rows: None,
        dbname: AVec::new(),
        keep: false,
        #[cfg(feature = "foreign_keys")]
        free: false,
    })
}

/// Where a source planned through its own database's catalog is read:
/// its table's root, and what decoding its rows needs (the columns'
/// defaults, the generated columns), with the index its `INDEXED BY`
/// names.
#[cfg(feature = "expr_index")]
type Placed = (
    u32,
    AVec<OwnedValue>,
    crate::query::Hint,
    Option<Box<crate::rules::GenCols>>,
);

/// `Placed` for table `name` of `c`, `ncols` columns wide.
#[cfg(feature = "expr_index")]
fn placed<T: Storage>(
    c: &Connection<T>,
    name: &[u8],
    ncols: usize,
    indexed: Option<crate::sql::IndexHint>,
    arena: &Arena,
) -> Result<Option<Placed>, T::Error> {
    let ca = &c.catalog_arena;
    let Some(t) = c
        .catalog
        .find_readable(ca, name)
        .filter(|t| t.columns.len() == ncols)
    else {
        return Ok(None);
    };
    let mut defaults = AVec::new();
    for x in t.columns.iter() {
        defaults.push(super::read_default(ca, x));
    }
    let hint = c.index_hint(arena, t, indexed)?;
    let gcols = if t.has_generated() {
        c.table_rules(arena, t)?.and_then(|r| r.gcols).map(Box::new)
    } else {
        None
    };
    Ok(Some((t.root, defaults, hint, gcols)))
}

/// Run one statement on `c` to completion.
async fn run_on<T: Storage>(c: &mut Connection<T>, sql: &[u8]) -> Result<(), T::Error> {
    let Ok(text) = core::str::from_utf8(sql) else {
        return Err(Error::Unsupported);
    };
    let prep: Boxed<'_, Result<Statement<'_, T>, T::Error>> = Box::pin(c.prepare(text));
    let mut st = prep.await?;
    loop {
        let step: Boxed<'_, Result<Step, T::Error>> = Box::pin(st.step());
        if step.await? == Step::Done {
            return Ok(());
        }
    }
}

/// The error budget one integrity-check row spends: each message of
/// a B-tree row (`*** in database x ***` and a line per message),
/// one for any other row; nothing for a lone `ok`.
fn ic_spent(v: &OwnedValue) -> i64 {
    match v {
        OwnedValue::Text(t) if t.as_slice() == b"ok" => 0,
        OwnedValue::Text(t) if t.as_slice().starts_with(b"*** in database ") => {
            t.iter().filter(|&&b| b == b'\n').count() as i64
        }
        _ => 1,
    }
}

/// Keep the integrity-check rows of `rows` that report something (not
/// a lone `ok`).
fn ic_keep(out: &mut super::pragma::Rows, rows: super::pragma::Rows) {
    for r in rows {
        if r.as_slice().first().is_some_and(|v| ic_spent(v) > 0) {
            out.push(r);
        }
    }
}

impl<S: Storage> Connection<S> {
    /// Set the storage hook ATTACH opens databases with (v0.16,
    /// `attach`): called with what the statement names — a file name
    /// as written, `:memory:` or a temporary database (`''` / NULL) —
    /// it returns the storage, or `None` for the pin's "unable to open
    /// database" (`SchemaKind::CannotOpenDatabase`). Without a hook
    /// the main storage's `Storage::open_attached` is asked, so a
    /// `no_std` caller supplies storage for attached names here (a
    /// flash partition per name, a shared `MemStorage`, ...). The
    /// storage must be of the main database's type; a database's
    /// journal and log are its own sidecars, and a commit across
    /// several of them writes a super-journal through the main
    /// storage's `Storage::open_named`.
    pub fn set_attach_hook(&mut self, hook: impl FnMut(AttachTarget<'_>) -> Option<S> + 'static) {
        self.attach_hook = Some(Box::new(hook));
    }

    /// The attached databases' names, in attach order (v0.16,
    /// `attach`; `PRAGMA database_list` shows them with their files).
    pub fn attached_names(&self) -> impl Iterator<Item = &[u8]> + '_ {
        self.attached.iter().map(|a| a.name.as_slice())
    }

    /// Attached database `i` (in attach order) and its name (v0.16,
    /// `attach`): for tools that read its catalog (`tables`,
    /// `view_columns`, ...). `None` past the last.
    pub fn attached_db(&self, i: usize) -> Option<(&[u8], &Connection<S>)> {
        self.attached
            .as_slice()
            .get(i)
            .map(|a| (a.name.as_slice(), &*a.conn))
    }

    /// The attached database named `name` (any case).
    pub(super) fn att_index(&self, name: &[u8]) -> Option<usize> {
        self.attached
            .iter()
            .position(|a| eq_ci(a.name.as_slice(), name))
    }

    /// The name this database goes by in schema-qualified names and
    /// in PRAGMA output: an attached database's own, else `main`.
    pub(super) fn schema_label(&self) -> &[u8] {
        match &self.alias {
            Some(a) => a.as_slice(),
            None if self.is_temp => b"temp",
            None => b"main",
        }
    }

    /// Where a name lives: `schema` as written, else the pin's search
    /// order (temp, main, then attached in attach order). `Err(())`
    /// for a schema no database has.
    pub(super) fn locate(
        &self,
        schema: Option<&[u8]>,
        name: &[u8],
        index: bool,
    ) -> core::result::Result<Loc, ()> {
        if let Some(q) = schema {
            if eq_ci(q, b"main") {
                return Ok(Loc::Main);
            }
            if eq_ci(q, b"temp") {
                return Ok(Loc::Temp);
            }
            return self.att_index(q).map(Loc::Att).ok_or(());
        }
        Ok([Loc::Temp, Loc::Main]
            .into_iter()
            .chain((0..self.attached.len()).map(Loc::Att))
            .find(|&l| self.holds(l, name, index))
            .unwrap_or(Loc::Nowhere))
    }

    /// Whether database `loc` has the object `name` (an index when
    /// `index`) that an unqualified name finds there (`locate`).
    fn holds(&self, loc: Loc, name: &[u8], index: bool) -> bool {
        match loc {
            Loc::Temp => self.temp_has(name, index) || super::temp::is_temp_schema_name(name),
            Loc::Main => {
                self.main_has(name, index)
                    || self.catalog.find_view(&self.catalog_arena, name).is_some()
            }
            Loc::Att(i) => self.attached.as_slice().get(i).is_some_and(|a| {
                let ca = &a.conn.catalog_arena;
                if index {
                    a.conn.catalog.find_index(ca, name).is_some()
                } else {
                    a.conn.catalog.taken(ca, name) == Some(false)
                        || crate::schema::Catalog::is_schema_name(name)
                }
            }),
            Loc::Nowhere => false,
        }
    }

    /// The database whose connection answers the table-valued
    /// function `n` (its name token `i`) as the pin does (v0.17 review
    /// fix: one run on an attached database read that database's
    /// objects): a pragma function's lone text argument's object, found
    /// in the pin's search order, else main (dbstat and argument-less
    /// or schema-naming pragma functions read main); `Nowhere` for one
    /// any database computes alike (and the pragma check tables,
    /// which main runs).
    fn fn_loc(&self, t: &[Token], i: Option<usize>, n: &[u8], arena: &Arena) -> Loc {
        let prag = n.get(..7).is_some_and(|p| eq_ci(p, b"pragma_")) && !super::temp::ic_fn(n);
        if !prag && !eq_ci(n, b"dbstat") {
            return Loc::Nowhere;
        }
        let arg = i.and_then(|i| match (t.get(i + 2), t.get(i + 3)) {
            (Some(a), Some(b)) if prag && matches!(b.tok, Tok::RParen) => match a.tok {
                Tok::Text(h) => Some(handle_bytes(arena, h)),
                _ => None,
            },
            _ => None,
        });
        match arg {
            Some(a) => [false, true]
                .into_iter()
                .map(|ix| self.locate(None, a, ix).unwrap_or(Loc::Nowhere))
                .find(|l| *l != Loc::Nowhere)
                .unwrap_or(Loc::Nowhere),
            None => Loc::Main,
        }
    }

    /// Whether `name` is a view in `loc`.
    fn is_view_in(&self, loc: Loc, name: &[u8]) -> bool {
        match loc {
            Loc::Main => self.catalog.find_view(&self.catalog_arena, name).is_some(),
            Loc::Temp => self.temp_view(name).is_some(),
            Loc::Att(i) => self.attached.as_slice().get(i).is_some_and(|a| {
                a.conn
                    .catalog
                    .find_view(&a.conn.catalog_arena, name)
                    .is_some()
            }),
            Loc::Nowhere => false,
        }
    }

    /// Route `sql` when it involves an attached database (see the
    /// module docs); `None` leaves it to the TEMP router and main.
    pub(super) fn route_attach(
        &self,
        sql: &[u8],
        toks: Option<&[Token]>,
        arena: &Arena,
    ) -> Result<Option<AttRoute>, S::Error> {
        self.route_attach_at(sql, toks, arena, 0)
    }

    /// `route_attach`, `depth` passes of `expand_views` in.
    fn route_attach_at(
        &self,
        sql: &[u8],
        toks: Option<&[Token]>,
        arena: &Arena,
        depth: usize,
    ) -> Result<Option<AttRoute>, S::Error> {
        if self.alias.is_some() || self.is_temp {
            return Ok(None);
        }
        // `sql`'s tokens, lexed by the caller (`None`: they did not lex).
        let Some(t) = toks else {
            return Ok(None);
        };
        // Nothing attached and no qualifier but main / temp: nothing
        // to route.
        let foreign = (0..t.len()).any(|i| {
            matches!(t.get(i + 1).map(|x| x.tok), Some(Tok::Dot))
                && ident(t, i, arena).is_some_and(|n| !eq_ci(n, b"main") && !eq_ci(n, b"temp"))
        });
        let word = |i: usize, w: &[u8]| matches!(t.get(i).map(|x| x.tok), Some(Tok::Ident(h, false)) if eq_ci(handle_bytes(arena, h), w));
        // v0.17: a write of a TEMP table may read main's tables (run
        // on the temp database, handed them as external sources).
        let temp_write = self.temp.is_some()
            && [&b"INSERT"[..], b"UPDATE", b"DELETE", b"REPLACE", b"WITH"]
                .iter()
                .any(|w| word(0, w));
        if self.attached.is_empty() && !foreign && !temp_write {
            return Ok(None);
        }
        let temp_kw = word(0, b"CREATE") && (word(1, b"TEMP") || word(1, b"TEMPORARY"));
        // The statement without its TEMP keyword (as the TEMP router
        // reads it).
        let mut text = AVec::new();
        match (temp_kw, t.get(1), t.get(2)) {
            (true, Some(a), Some(b)) => {
                text.extend_from_slice(sql.get(..a.offset).unwrap_or_default());
                text.extend_from_slice(sql.get(b.offset..).unwrap_or_default());
            }
            _ => text.extend_from_slice(sql),
        }
        // (`error_text` reads the statement itself where it can: a name
        // out of the copy has no place in it.)
        let src = if cfg!(feature = "error_text") && !temp_kw {
            sql
        } else {
            text.as_slice()
        };
        let parsed = crate::sql::parser::parse_with_tokens::<S::Error>(src, arena, self.lim());
        let Ok((ast, toks)) = parsed else {
            return Ok(None);
        };
        let t = toks.as_slice();
        let body = match &ast {
            Ast::With { body, .. } => body.as_ref(),
            a => a,
        };
        let att_name = |i: usize| self.attached.as_slice().get(i).map(|a| a.name.as_slice());
        // The text with the given qualifier tokens (`aux.`) cut.
        let cut = |ks: &[usize]| {
            let mut cuts = AVec::new();
            for &k in ks {
                if let (Some(a), Some(b)) = (t.get(k), t.get(k + 2)) {
                    cuts.push((a.offset, b.offset));
                }
            }
            apply_cuts(src, &mut cuts)
        };
        let on = |db: usize, sql: AVec<u8>, ext: AVec<ExtReq>| {
            Ok(Some(AttRoute::On(Box::new(OnRoute {
                db,
                sql,
                ext,
                lock: true,
                #[cfg(feature = "indexes")]
                whole: super::xfer::Whole::of(&ast, arena),
            }))))
        };
        match body {
            Ast::Attach { .. }
            | Ast::Detach { .. }
            | Ast::Begin
            | Ast::BeginImmediate { .. }
            | Ast::Commit
            | Ast::Rollback
            | Ast::Savepoint { .. }
            | Ast::Release { .. }
            | Ast::RollbackTo { .. } => return Ok(None),
            Ast::Pragma {
                schema,
                name,
                value,
                ..
            } => {
                let p = super::pragma::lookup::<S::Error>(handle_bytes(arena, *name))
                    .ok()
                    .flatten();
                if p.is_some_and(|p| p.connection_wide() || p == super::pragma::Prag::DatabaseList)
                {
                    return Ok(None);
                }
                return match schema {
                    Some(h) => {
                        let q = handle_bytes(arena, *h);
                        if eq_ci(q, b"main") || eq_ci(q, b"temp") {
                            return Ok(None);
                        }
                        let Some(i) = self.att_index(q) else {
                            return Err(unknown_db(arena, q));
                        };
                        let k = tok_index(t, *h).unwrap_or(0);
                        // The pin reads no page for these (v0.16 review
                        // fix: DETACH inside a transaction succeeds).
                        let lock = !p.is_some_and(|p| p.no_lock());
                        Ok(Some(AttRoute::On(Box::new(OnRoute {
                            db: i,
                            sql: cut(&[k]),
                            ext: AVec::new(),
                            lock,
                            #[cfg(feature = "indexes")]
                            whole: None,
                        }))))
                    }
                    None => {
                        let Some(v) = value else {
                            return Ok(None);
                        };
                        let n = handle_bytes(arena, *v);
                        match self.locate(None, n, false) {
                            Ok(Loc::Att(i)) => on(i, copy_vec(src), AVec::new()),
                            _ => match self.locate(None, n, true) {
                                Ok(Loc::Att(i)) => on(i, copy_vec(src), AVec::new()),
                                _ => Ok(None),
                            },
                        }
                    }
                };
            }
            Ast::Vacuum { schema, .. } => {
                let Some(h) = schema else {
                    return Ok(None);
                };
                let Some(i) = self.att_index(handle_bytes(arena, *h)) else {
                    return Ok(None);
                };
                // `VACUUM aux [INTO x]` is `VACUUM [INTO x]` there.
                let k = tok_index(t, *h).unwrap_or(0);
                let mut cuts = AVec::new();
                if let (Some(a), Some(b)) = (t.get(k), t.get(k + 1)) {
                    cuts.push((a.offset, b.offset));
                } else if let Some(a) = t.get(k) {
                    cuts.push((a.offset, src.len()));
                }
                return on(i, apply_cuts(src, &mut cuts), AVec::new());
            }
            Ast::Reindex { schema, name } | Ast::Analyze { schema, name } => {
                let analyze = matches!(body, Ast::Analyze { .. });
                if let Some(h) = schema {
                    let q = handle_bytes(arena, *h);
                    if let Some(i) = self.att_index(q) {
                        let k = tok_index(t, *h).unwrap_or(0);
                        return on(i, cut(&[k]), AVec::new());
                    }
                    return Ok(None);
                }
                let Some(n) = name.map(|h| handle_bytes(arena, h)) else {
                    return Ok(None);
                };
                // `ANALYZE aux` analyzes that database.
                if analyze && let Some(i) = self.att_index(n) {
                    return on(i, copy_vec(b"ANALYZE"), AVec::new());
                }
                if !analyze && crate::record::Coll::lookup(n, arena).is_some() {
                    return Ok(None);
                }
                for index in [false, true] {
                    if let Ok(Loc::Att(i)) = self.locate(None, n, index) {
                        return on(i, copy_vec(src), AVec::new());
                    }
                }
                return Ok(None);
            }
            #[cfg(feature = "triggers")]
            Ast::CreateTrigger(ct) => return self.route_trigger(ct, temp_kw, t, src, arena),
            #[cfg(feature = "triggers")]
            Ast::DropTrigger { name, if_exists } => {
                let n = handle_bytes(arena, *name);
                let k = tok_index(t, *name).and_then(|i| schema_tok(t, i));
                match k.and_then(|k| ident(t, k, arena)) {
                    Some(q) if eq_ci(q, b"main") || eq_ci(q, b"temp") => return Ok(None),
                    Some(q) => {
                        return match self.att_index(q) {
                            Some(i) => on(i, cut(&[k.unwrap_or(0)]), AVec::new()),
                            None if *if_exists => Ok(Some(AttRoute::Nothing)),
                            None => Err(says!(
                                arena,
                                UnknownTrigger,
                                "no such trigger: {}",
                                Qn(Some(q), n)
                            )),
                        };
                    }
                    None => {}
                }
                let in_main_or_temp = self.catalog.find_trigger(&self.catalog_arena, n).is_some()
                    || self
                        .temp
                        .as_ref()
                        .is_some_and(|c| c.catalog.find_trigger(&c.catalog_arena, n).is_some());
                if in_main_or_temp {
                    return Ok(None);
                }
                for (i, a) in self.attached.iter().enumerate() {
                    if a.conn
                        .catalog
                        .find_trigger(&a.conn.catalog_arena, n)
                        .is_some()
                    {
                        return on(i, copy_vec(src), AVec::new());
                    }
                }
                return Ok(None);
            }
            _ => {}
        }
        // The statement's target (written database) and its token:
        // a WITH clause lists its CTEs' names before it (review fix:
        // the first name was taken as the target).
        let target = match body {
            Ast::Insert { table, .. }
            | Ast::Update { table, .. }
            | Ast::Delete { table, .. }
            | Ast::AlterAddColumn { table, .. }
            | Ast::AlterRename { table, .. }
            | Ast::AlterRenameColumn { table, .. }
            | Ast::AlterDropColumn { table, .. } => Some(*table),
            #[cfg(feature = "alter_constraints")]
            Ast::AlterConstraint { table, .. } => Some(*table),
            Ast::DropTable { name, .. }
            | Ast::DropView { name, .. }
            | Ast::DropIndex { name, .. } => Some(*name),
            _ => None,
        };
        let target_tok = target.and_then(|h| tok_index(t, h));
        // Every table / view / index name of the statement.
        let mut names = AVec::new();
        let mut ctes = AVec::new();
        let created = ast_names(&ast, &mut names, &mut ctes);
        let mut refs: AVec<Ref> = AVec::new();
        let mut placed: AVec<usize> = AVec::new();
        // The databases that answer its table-valued functions
        // (`fn_loc`).
        let mut fns: AVec<Loc> = AVec::new();
        for (at, (h, kind)) in names.iter().enumerate() {
            let n = handle_bytes(arena, *h);
            if *kind == Kind::Func {
                fns.push(self.fn_loc(t, tok_index(t, *h), n, arena));
                continue;
            }
            if *kind == Kind::Qual {
                continue;
            }
            // A name the parser copied (`x IN aux.t`) is found by its
            // text among the qualified names not yet placed.
            let i = tok_index(t, *h).or_else(|| {
                (0..t.len()).find(|&k| {
                    ident(t, k, arena).is_some_and(|y| eq_ci(y, n))
                        && schema_tok(t, k).is_some()
                        && !placed.as_slice().contains(&k)
                })
            });
            if let Some(i) = i {
                placed.push(i);
            }
            let sk = i.and_then(|i| schema_tok(t, i));
            let schema = sk.and_then(|k| ident(t, k, arena));
            // A CTE name never names the target.
            if schema.is_none() && i != target_tok && is_cte(ctes.as_slice(), at, n, arena) {
                continue;
            }
            // A table-valued pragma function (or dbstat) is answered as
            // `fn_loc` says, whatever its qualifier (the pin ignores it).
            if (n.get(..7).is_some_and(|p| eq_ci(p, b"pragma_")) || eq_ci(n, b"dbstat"))
                && !self.catalog.taken(&self.catalog_arena, n).is_some()
            {
                fns.push(self.fn_loc(t, i, n, arena));
                continue;
            }
            // An attached database has no TEMP schema table.
            if schema.is_some_and(|q| self.att_index(q).is_some())
                && super::temp::is_temp_schema_name(n)
            {
                return Err(says!(
                    arena,
                    UnknownTable,
                    "no such table: {}",
                    Qn(schema, n)
                ));
            }
            let loc = match self.locate(schema, n, *kind == Kind::Index) {
                Ok(l) => l,
                Err(()) => {
                    let if_exists = matches!(
                        body,
                        Ast::DropTable {
                            if_exists: true,
                            ..
                        } | Ast::DropView {
                            if_exists: true,
                            ..
                        } | Ast::DropIndex {
                            if_exists: true,
                            ..
                        }
                    );
                    if if_exists {
                        return Ok(Some(AttRoute::Nothing));
                    }
                    let q = Qn(schema, n);
                    return Err(if *kind == Kind::Index {
                        says!(arena, UnknownIndex, "no such index: {q}")
                    } else {
                        let what = match body {
                            Ast::DropView { .. } => "view",
                            _ => "table",
                        };
                        says!(arena, UnknownTable, "no such {what}: {q}")
                    });
                }
            };
            refs.push(Ref {
                loc,
                tok: i,
                schema_tok: sk,
                name: copy_vec(n),
                schema: schema.map(copy_vec),
            });
        }
        // Three-part column names `aux.t.c`: their schema token.
        let mut three: AVec<(usize, Loc)> = AVec::new();
        for k in 0..t.len() {
            let pat = matches!(
                (
                    t.get(k + 1).map(|x| x.tok),
                    t.get(k + 2).map(|x| x.tok),
                    t.get(k + 3).map(|x| x.tok),
                    t.get(k + 4).map(|x| x.tok)
                ),
                (
                    Some(Tok::Dot),
                    Some(Tok::Ident(..)),
                    Some(Tok::Dot),
                    Some(Tok::Ident(..))
                )
            ) && !(k > 0 && matches!(t.get(k - 1).map(|x| x.tok), Some(Tok::Dot)));
            if !pat || placed.as_slice().contains(&(k + 2)) {
                continue;
            }
            if let Some(q) = ident(t, k, arena) {
                let loc = if eq_ci(q, b"main") {
                    Loc::Main
                } else if eq_ci(q, b"temp") {
                    Loc::Temp
                } else {
                    self.att_index(q).map_or(Loc::Nowhere, Loc::Att)
                };
                three.push((k, loc));
            }
        }
        // The created object's database.
        let mut created_loc = None;
        let mut created_tok = None;
        if let Some((h, is_index)) = created {
            let sk = tok_index(t, h).and_then(|i| schema_tok(t, i));
            created_tok = sk;
            let loc = match sk.and_then(|k| ident(t, k, arena)) {
                Some(q) if eq_ci(q, b"main") => Loc::Main,
                Some(q) if eq_ci(q, b"temp") => Loc::Temp,
                Some(q) => match self.att_index(q) {
                    Some(i) => Loc::Att(i),
                    None => return Err(unknown_db(arena, q)),
                },
                None if temp_kw => Loc::Temp,
                // An index of a TEMP table is the temp database's
                // (the TEMP router decides).
                None if is_index => Loc::Main,
                None => Loc::Main,
            };
            created_loc = Some(loc);
        }
        // A main view may not name another database's objects with a
        // qualifier (table-valued pragma functions included; three-part
        // column names are not checked, as on the pin); unqualified,
        // they bind to main (stored, and read later as the pin does).
        if let Ast::CreateView { name, .. } = body
            && created_loc == Some(Loc::Main)
            && let Some(q) = foreign_names(&ast, t, arena, b"main")
        {
            return Err(cross_ref(arena, "view", *name, q));
        }
        // A write of a TEMP view (through its INSTEAD OF triggers,
        // #96): its columns, for the temp database.
        #[cfg(feature = "temp_triggers")]
        if depth == 0
            && let Some(r) = target_tok.and_then(|k| refs.iter().find(|r| r.tok == Some(k)))
            && r.loc == Loc::Temp
            && matches!(
                body,
                Ast::Insert { .. } | Ast::Update { .. } | Ast::Delete { .. }
            )
        {
            self.note_view_cols(r.name.as_slice(), arena)?;
        }
        // Main reads a virtual table that reads another database, and
        // feeds an INSERT its rows (`session::vtab_db`).
        #[cfg(feature = "vtab_db")]
        let crosses =
            |r: &Ref| self.vt_in(db_index(r.loc), r.name.as_slice()).1 && target_tok != r.tok;
        #[cfg(feature = "vtab_db")]
        if let Some(target) = refs.iter().find(|r| r.tok == target_tok && r.tok.is_some())
            && matches!(target.loc, Loc::Temp | Loc::Att(_))
        {
            let vt = |r: &Ref| self.vt_in(db_index(r.loc), r.name.as_slice()).0;
            let away = |l: Loc| l != target.loc && l != Loc::Nowhere;
            let own = vt(target) && target.loc == Loc::Temp;
            if refs
                .iter()
                .any(|r| r.tok != target_tok && (crosses(r) || (away(r.loc) && (own || vt(r)))))
                || (own && fns.iter().any(|l| away(*l)))
            {
                let cut = target
                    .schema_tok
                    .and_then(|k| Some((t.get(k)?.offset, t.get(k + 2)?.offset)));
                if let Some((sql, feed)) = self.feed_route(&ast, src, t, cut, arena)? {
                    let mut ext = AVec::new();
                    ext.push(feed);
                    let db = match target.loc {
                        Loc::Att(i) => i,
                        _ => TEMP_DB,
                    };
                    return on(db, sql, ext);
                }
            }
        }
        let any_att = refs.iter().any(|r| matches!(r.loc, Loc::Att(_)))
            || matches!(created_loc, Some(Loc::Att(_)))
            || three.iter().any(|x| matches!(x.1, Loc::Att(_)));
        let target_ref = target_tok.and_then(|k| refs.iter().find(|r| r.tok == Some(k)));
        // v0.17: a TEMP write reading main that the TEMP router does
        // not feed (it feeds a plain INSERT ... SELECT and CTAS):
        // UPDATE, DELETE, INSERT VALUES, and a WITH-prefixed, upsert
        // or RETURNING INSERT ... SELECT (review fix).
        let with = matches!(ast, Ast::With { .. });
        // (Or a table-valued function that asks main for its rows.)
        let main_fn = cfg!(feature = "temp_triggers")
            && names.iter().any(|(h, _)| {
                let n = handle_bytes(arena, *h);
                use super::temp::{eponymous, ic_fn, prag_fn};
                eponymous(n) || ic_fn(n) || prag_fn(n)
            });
        let temp_reads = match body {
            Ast::Update { .. } | Ast::Delete { .. } | Ast::Insert { select: None, .. } => true,
            Ast::Insert {
                upsert, returning, ..
            } => {
                #[cfg(feature = "params")]
                let binds = super::temp::has_params(t);
                #[cfg(not(feature = "params"))]
                let binds = false;
                with || upsert.is_some()
                    || !returning.is_empty()
                    || binds
                    || target_ref.is_some_and(|r| self.is_view_in(r.loc, r.name.as_slice()))
            }
            _ => false,
        } && target_ref.is_some_and(|r| r.loc == Loc::Temp)
            && (refs.iter().any(|r| r.loc == Loc::Main) || main_fn);
        if !any_att && !temp_reads {
            // v0.17: a TEMP write reading a TEMP view, which may read
            // other databases' tables: written in, and run on the temp
            // database with them if it does (`expand_views`).
            if created.is_none()
                && target_ref.is_some_and(|r| r.loc == Loc::Temp)
                && matches!(
                    body,
                    Ast::Insert { .. } | Ast::Update { .. } | Ast::Delete { .. }
                )
                && let Some(r) = self.expand_views(
                    src,
                    t,
                    refs.as_slice(),
                    Loc::Nowhere,
                    ctes.as_slice(),
                    (None, target_tok),
                    arena,
                    depth,
                )?
                && matches!(r, AttRoute::On(_) | AttRoute::Temp(_))
            {
                return Ok(Some(r));
            }
            // A statement of main with CTEs of its own that reads a TEMP
            // view: one may be named like the view, or like a table the
            // view reads, which the TEMP router refuses (#99).
            if !ctes.is_empty()
                && created_loc != Some(Loc::Temp)
                && !target_ref.is_some_and(|r| r.loc == Loc::Temp)
                && matches!(
                    body,
                    Ast::Select(_)
                        | Ast::Insert { .. }
                        | Ast::Update { .. }
                        | Ast::Delete { .. }
                        | Ast::CreateTable { .. }
                )
            {
                return self.expand_views(
                    src,
                    t,
                    refs.as_slice(),
                    Loc::Main,
                    ctes.as_slice(),
                    (created.map(|c| c.0), target_tok),
                    arena,
                    depth,
                );
            }
            return Ok(None);
        }
        let home = match (created_loc, target_ref, body) {
            (Some(l), _, _) => l,
            (None, Some(r), _) => r.loc,
            // (A query reading `pragma_integrity_check` checks every
            // database: main runs it, v0.17.)
            (None, None, Ast::Select(_))
                if names.iter().any(|(h, _)| {
                    let n = handle_bytes(arena, *h);
                    super::temp::ic_fn(n) || super::temp::prag_fn(n)
                }) =>
            {
                Loc::Main
            }
            (None, None, Ast::Select(_)) => {
                let mut dbs = refs
                    .iter()
                    .map(|r| {
                        #[cfg(feature = "vtab_db")]
                        if crosses(r) {
                            return Loc::Main;
                        }
                        r.loc
                    })
                    .chain(three.iter().map(|x| x.1))
                    .chain(fns.iter().copied())
                    .filter(|l| *l != Loc::Nowhere);
                match dbs.next() {
                    Some(Loc::Att(i)) if dbs.all(|l| l == Loc::Att(i)) => Loc::Att(i),
                    _ => Loc::Main,
                }
            }
            _ => return Ok(None),
        };
        // Run on database `db` (`own`, an attached one or TEMP_DB):
        // its own names lose their qualifier (`created` too), the
        // other databases' tables are handed over as external
        // sources. A view elsewhere is not (a write gets it written in
        // first: `expand_views`, v0.17). v0.17: an unqualified name
        // of another database that the statement also names in its own
        // gets that database's qualifier, and a three-part name of
        // another database reaches its external source
        // (`SourceDesc::dbname`).
        let ext_on = |db: usize, own: Loc, mut ks: AVec<usize>| {
            let mine = |r: &Ref| r.loc == own || r.loc == Loc::Nowhere;
            // A table-valued function another database answers is not
            // handed over (v0.17 review fix: it read this one's). With
            // `temp_triggers` the statement asks main for its rows
            // (`trigger::xdb::MainFn`).
            #[cfg(not(feature = "temp_triggers"))]
            if fns.iter().any(|l| *l != own && *l != Loc::Nowhere) {
                return Err(Error::Unsupported);
            }
            for r in refs.iter() {
                // (Kept where a CTE has the name, which the name alone
                // would read: v0.17 fix.)
                if r.loc == own
                    && let Some(k) = r.schema_tok
                    && (r.tok == target_tok
                        || !names_cte(ctes.as_slice(), r.name.as_slice(), arena))
                {
                    ks.push(k);
                }
            }
            // Its own three-part names keep their schema: its sources
            // answer to its name there (`own_dbname`), and a cut one
            // could name another database's same-named table.
            let mut cuts = AVec::new();
            for &k in ks.iter() {
                if let (Some(a), Some(b)) = (t.get(k), t.get(k + 2)) {
                    cuts.push((a.offset, b.offset, AVec::new()));
                }
            }
            let mut ext = AVec::new();
            for r in refs.iter().filter(|r| !mine(r)) {
                if self.is_view_in(r.loc, r.name.as_slice()) {
                    return Err(Error::Unsupported);
                }
                let (db, label) = match r.loc {
                    Loc::Main => (0, &b"main"[..]),
                    Loc::Temp => (1, &b"temp"[..]),
                    Loc::Att(j) => (
                        u8::try_from(j + 2).unwrap_or(u8::MAX),
                        att_name(j).unwrap_or_default(),
                    ),
                    Loc::Nowhere => continue,
                };
                let mut schema = r.schema.clone();
                if schema.is_none()
                    && refs
                        .iter()
                        .any(|o| o.loc == own && eq_ci(o.name.as_slice(), r.name.as_slice()))
                {
                    let Some(at) = r.tok.and_then(|k| t.get(k)).map(|x| x.offset) else {
                        return Err(Error::Unsupported);
                    };
                    let mut q = super::alter::quoted(label);
                    q.push(b'.');
                    cuts.push((at, at, q));
                    schema = Some(copy_vec(label));
                }
                #[cfg(feature = "vtab_db")]
                if self.vt_in(usize::from(db), r.name.as_slice()).0 {
                    ext.push(self.vt_req(schema, r.name.as_slice(), db));
                    continue;
                }
                ext.push(ExtReq {
                    schema,
                    name: r.name.clone(),
                    db,
                    keep: false,
                    #[cfg(feature = "foreign_keys")]
                    free: false,
                    #[cfg(feature = "vtab_db")]
                    sql: AVec::new(),
                });
            }
            // A three-part name of a database the statement reads no
            // table of is not modelled.
            if three
                .iter()
                .any(|x| x.1 != own && x.1 != Loc::Nowhere && !refs.iter().any(|r| r.loc == x.1))
            {
                return Err(Error::Unsupported);
            }
            on(db, edit(src, &mut cuts), ext)
        };
        match home {
            Loc::Main | Loc::Nowhere => {
                if matches!(body, Ast::CreateView { .. }) {
                    // Checked above.
                    return Ok(None);
                }
                if matches!(
                    body,
                    Ast::CreateIndex { .. }
                        | Ast::DropTable { .. }
                        | Ast::DropView { .. }
                        | Ast::DropIndex { .. }
                        | Ast::AlterAddColumn { .. }
                        | Ast::AlterRename { .. }
                        | Ast::AlterRenameColumn { .. }
                        | Ast::AlterDropColumn { .. }
                ) {
                    return Ok(None);
                }
                #[cfg(feature = "alter_constraints")]
                if matches!(body, Ast::AlterConstraint { .. }) {
                    return Ok(None);
                }
                // (TEMP views it reads too are written in, #99.)
                if let Some(r) = self.expand_views(
                    src,
                    t,
                    refs.as_slice(),
                    Loc::Main,
                    ctes.as_slice(),
                    (created.map(|c| c.0), target_tok),
                    arena,
                    depth,
                )? {
                    return Ok(Some(r));
                }
                // A query, or a write of main, reading attached
                // tables: main reads them (`ext_source`).
                Ok(Some(AttRoute::Main))
            }
            Loc::Temp => {
                #[cfg(feature = "vtab")]
                if matches!(body, Ast::CreateVirtual { .. }) {
                    return Ok(None);
                }
                if matches!(body, Ast::CreateView { .. }) {
                    return Ok(None);
                }
                // A temp write fed by a SELECT main plans (it reads the
                // attached tables): INSERT INTO temp.x SELECT ..., CREATE
                // TEMP TABLE x AS SELECT ....
                let create_temp = created_loc == Some(Loc::Temp);
                match self.fed_route(&ast, &text, t, create_temp, arena)? {
                    Some(f) => Ok(Some(AttRoute::Temp(super::temp::Route::TempFed(Box::new(
                        f,
                    ))))),
                    // v0.17: a TEMP write reading other databases runs on
                    // the temp database with their tables handed over —
                    // their views written in (`expand_views`).
                    None if created.is_none()
                        && matches!(
                            body,
                            Ast::Insert { .. } | Ast::Update { .. } | Ast::Delete { .. }
                        ) =>
                    {
                        if let Some(r) = self.expand_views(
                            src,
                            t,
                            refs.as_slice(),
                            Loc::Temp,
                            ctes.as_slice(),
                            (created.map(|c| c.0), target_tok),
                            arena,
                            depth,
                        )? {
                            return Ok(Some(r));
                        }
                        ext_on(TEMP_DB, Loc::Temp, opt_vec(None))
                    }
                    None => Err(Error::Unsupported),
                }
            }
            Loc::Att(i) => {
                if temp_kw {
                    return Err(super::temp::unqualified(arena));
                }
                #[cfg(feature = "vtab_db")]
                self.vt_check(body, arena)?;
                match body {
                    Ast::CreateView { name, .. } => {
                        // Its names bind to its own database; a
                        // qualifier naming another is the pin's error.
                        if let Some(q) =
                            foreign_names(&ast, t, arena, att_name(i).unwrap_or_default())
                        {
                            return Err(cross_ref(arena, "view", *name, q));
                        }
                        let ks: AVec<usize> = opt_vec(created_tok);
                        return on(i, cut(ks.as_slice()), AVec::new());
                    }
                    Ast::CreateIndex { table, .. } => {
                        // `CREATE INDEX aux.i ON aux.t` is the pin's
                        // syntax error.
                        if let Some(k) = tok_index(t, *table)
                            && schema_tok(t, k).is_some()
                        {
                            return Err(Error::Parse {
                                offset: t.get(k).map_or(0, |x| x.offset),
                                kind: crate::error::ParseKind::UnexpectedToken,
                            });
                        }
                        let ks: AVec<usize> = opt_vec(created_tok);
                        return on(i, cut(ks.as_slice()), AVec::new());
                    }
                    // v0.17: a write reading other databases' views gets
                    // them written in.
                    Ast::Insert { .. }
                    | Ast::Update { .. }
                    | Ast::Delete { .. }
                    | Ast::CreateTable { .. } => {
                        if let Some(r) = self.expand_views(
                            src,
                            t,
                            refs.as_slice(),
                            Loc::Att(i),
                            ctes.as_slice(),
                            (created.map(|c| c.0), target_tok),
                            arena,
                            depth,
                        )? {
                            return Ok(Some(r));
                        }
                    }
                    _ => {}
                }
                ext_on(i, Loc::Att(i), opt_vec(created_tok))
            }
        }
    }

    /// A write of database `own` (an attached one or TEMP) whose text
    /// `src` (tokens `t`, names `refs`, CTEs `ctes`; `made` the table a
    /// CREATE TABLE ... AS SELECT makes) reads another database's view
    /// (v0.17; the pin expands a view where it is read): the statement
    /// again with each such view, and each view it reads, written in as
    /// a common table expression first in the query's WITH list (each
    /// after the ones it reads), every reference's qualifier cut — then
    /// routed again, so the tables the views read are handed over as
    /// external sources. A view's table names are qualified with the
    /// database they bind to: a main or attached view's own (the pin's
    /// `DbFixer`), a TEMP view's by the pin's search order. `None` when
    /// the statement reads no such view. Where a view's name means
    /// something else too (a CTE of the statement's own, another object
    /// it also reads), the CTEs get names of their own (`Views::apart`,
    /// #99). `own` Nowhere or Main: TEMP views only, for a write of TEMP
    /// and for a statement of main, which runs there.
    #[allow(clippy::too_many_arguments)]
    fn expand_views(
        &self,
        src: &[u8],
        t: &[Token],
        refs: &[Ref],
        own: Loc,
        ctes: &[Cte],
        (made, target): (Option<crate::arena::ABytes>, Option<usize>),
        arena: &Arena,
        depth: usize,
    ) -> Result<Option<AttRoute>, S::Error> {
        let temp_only = matches!(own, Loc::Nowhere | Loc::Main);
        let foreign = |r: &Ref| {
            r.loc != Loc::Nowhere
                && (!temp_only || r.loc == Loc::Temp)
                && self.is_view_in(r.loc, r.name.as_slice())
                // (On the temp database too, a TEMP view over others.)
                && (r.loc != own
                    || (own == Loc::Temp
                        && self
                            .temp_view_reads_main(r.name.as_slice(), arena)
                            .unwrap_or(false)))
                // (A written view is still the target once written in.)
                && !(depth > 0 && names_cte(ctes, r.name.as_slice(), arena))
        };
        if !refs.iter().any(foreign) {
            return Ok(None);
        }
        if depth >= 4 {
            return Err(Error::Unsupported);
        }
        let mut views = Views {
            list: AVec::new(),
            user: ctes,
            apart: false,
            clash: false,
        };
        let mut cuts: AVec<(usize, usize, AVec<u8>)> = AVec::new();
        loop {
            for r in refs.iter().filter(|r| foreign(r)) {
                let n = r.name.as_slice();
                // (The written view keeps its name: its rows are read
                // by it.)
                if views.apart && r.tok == target {
                    return Err(Error::Unsupported);
                }
                let cut = r.tok.and_then(|i| {
                    read_cte(src, t, (i, r.schema_tok), (r.loc, n), views.apart, arena)
                });
                let Some(cut) = cut else {
                    return Err(Error::Unsupported);
                };
                cuts.push(cut);
                self.view_cte(r.loc, n, arena, &mut views, 0)?;
            }
            let list = &views.list;
            let clash = views.clash
                || list.iter().any(|(l, n, _)| {
                    let n = n.as_slice();
                    refs.iter()
                        .any(|o| o.loc != *l && eq_ci(o.name.as_slice(), n))
                        || names_cte(ctes, n, arena)
                        || list
                            .iter()
                            .any(|(l2, n2, _)| l2 != l && eq_ci(n2.as_slice(), n))
                });
            if views.apart || !clash {
                break;
            }
            views.apart = true;
            views.list.clear();
            cuts.clear();
        }
        // A three-part column name of such a view (`temp.v.k`) reads
        // its CTE (`v.k`).
        for k in 0..t.len() {
            let dotted = |i: usize| matches!(t.get(i).map(|x| x.tok), Some(Tok::Dot));
            if !(dotted(k + 1) && dotted(k + 3)) || (k > 0 && dotted(k - 1)) {
                continue;
            }
            let (Some(q), Some(n), Some(a), Some(b)) = (
                ident(t, k, arena),
                ident(t, k + 2, arena),
                t.get(k),
                t.get(k + 2),
            ) else {
                continue;
            };
            let viewed = refs.iter().any(|r| {
                foreign(r)
                    && eq_ci(r.name.as_slice(), n)
                    && self.locate(Some(q), n, false) == Ok(r.loc)
            });
            if viewed {
                cuts.push((a.offset, b.offset, AVec::new()));
            }
        }
        let mut list = AVec::new();
        for (_, _, cte) in views.list.iter() {
            if !list.is_empty() {
                list.extend_from_slice(b", ");
            }
            list.extend_from_slice(cte.as_slice());
        }
        // The query starts the statement, or follows the AS of a
        // CREATE TABLE ... AS SELECT.
        let start = match made {
            None => 0,
            Some(h) => {
                let at = super::temp::view_head(t, h, arena).map(|h| h.2);
                let Some(k) = t.iter().position(|x| Some(x.offset) == at) else {
                    return Err(Error::Unsupported);
                };
                k
            }
        };
        let word = |i: usize, w: &[u8]| matches!(t.get(start + i).map(|x| x.tok), Some(Tok::Ident(h, false)) if eq_ci(handle_bytes(arena, h), w));
        let with = word(0, b"WITH");
        let k = match with {
            true if word(1, b"RECURSIVE") => 2,
            true => 1,
            false => 0,
        };
        let Some(at) = t.get(start + k).map(|x| x.offset) else {
            return Err(Error::Unsupported);
        };
        if with {
            list.extend_from_slice(b", ");
            cuts.push((at, at, list));
        } else {
            let mut w = copy_vec(b"WITH ");
            w.extend_from_slice(list.as_slice());
            w.push(b' ');
            cuts.push((at, at, w));
        }
        let text = edit(src, &mut cuts);
        if own == Loc::Main {
            return Ok(Some(AttRoute::Temp(super::temp::Route::MainAs(text))));
        }
        let toks = crate::sql::parser::tokens::<S::Error>(text.as_slice(), arena)?;
        match self.route_attach_at(text.as_slice(), Some(toks.as_slice()), arena, depth + 1)? {
            Some(r @ (AttRoute::On(_) | AttRoute::Temp(_))) => Ok(Some(r)),
            // (Only TEMP views over temp tables: the original runs.)
            _ if own == Loc::Nowhere => Ok(Some(AttRoute::Main)),
            _ => Err(Error::Unsupported),
        }
    }

    /// Keep the columns of the TEMP view `name` for the temp database
    /// (`TrigState::view_cols`) when it has triggers and reads other
    /// databases, whose tables only main can plan.
    #[cfg(feature = "temp_triggers")]
    fn note_view_cols(&self, name: &[u8], arena: &Arena) -> Result<(), S::Error> {
        let Some(tc) = self.temp.as_deref() else {
            return Ok(());
        };
        if self.temp_view(name).is_none()
            || tc
                .catalog
                .triggers_on(&tc.catalog_arena, name)
                .next()
                .is_none()
        {
            return Ok(());
        }
        let cols = self.temp_view_cols(name, arena)?;
        let mut known = tc.trig.view_cols.borrow_mut();
        if let Some(i) = known.iter().position(|v| eq_ci(v.0.as_slice(), name)) {
            known.remove_at(i);
        }
        if let Some(c) = cols {
            known.push((copy_vec(name), c));
        }
        Ok(())
    }

    /// The column names of the TEMP view `name`, read on main with the
    /// views written in (`view_cte`); `None` when it reads only the
    /// temp database.
    #[cfg(feature = "temp_triggers")]
    pub(super) fn temp_view_cols(
        &self,
        name: &[u8],
        arena: &Arena,
    ) -> Result<Option<AVec<AVec<u8>>>, S::Error> {
        if !self.temp_view_reads_main(name, arena)? {
            return Ok(None);
        }
        // (Named apart, no two of them clash.)
        let mut views = Views {
            list: AVec::new(),
            user: &[],
            apart: true,
            clash: false,
        };
        self.view_cte(Loc::Temp, name, arena, &mut views, 0)?;
        let mut sql = copy_vec(b"WITH ");
        for (i, (_, _, cte)) in views.list.iter().enumerate() {
            if i > 0 {
                sql.extend_from_slice(b", ");
            }
            sql.extend_from_slice(cte.as_slice());
        }
        sql.extend_from_slice(b" SELECT * FROM ");
        sql.extend_from_slice(cte_name(Loc::Temp, name, true).as_slice());
        let ast = crate::sql::parse::<S::Error>(sql.as_slice(), arena, self.lim())?;
        let expanded = self.expand_ast(arena, &ast)?;
        let Some(Ast::Select(s)) = expanded.as_ref().or(Some(&ast)) else {
            return Err(Error::Unsupported);
        };
        // (The other databases' tables it meets are not the
        // statement's.)
        let ext = core::mem::take(&mut *self.ext.borrow_mut());
        let plan = self.plan_uncoded(s, arena, false);
        *self.ext.borrow_mut() = ext;
        let mut names = self.result_col_names(&plan?, (0, 0))?;
        crate::rules::unique_names::<S::Error>(names.as_mut_slice())?;
        Ok(Some(names))
    }

    /// Add view `name` of database `loc` to `views` as a common table
    /// expression, `"name"(columns) AS (body)`, after the views it
    /// reads (`expand_views`): its body's table names qualified, the
    /// views it reads left to their CTEs.
    fn view_cte(
        &self,
        loc: Loc,
        name: &[u8],
        arena: &Arena,
        views: &mut Views<'_>,
        depth: usize,
    ) -> Result<(), S::Error> {
        if views
            .list
            .iter()
            .any(|(l, n, _)| *l == loc && eq_ci(n.as_slice(), name))
        {
            return Ok(());
        }
        if depth >= 32 {
            return Err(Error::Unsupported);
        }
        let label = |l: Loc| match l {
            Loc::Main => Some(&b"main"[..]),
            Loc::Temp => Some(&b"temp"[..]),
            Loc::Att(j) => self.attached.as_slice().get(j).map(|a| a.name.as_slice()),
            Loc::Nowhere => None,
        };
        // (Written in, its text no longer reads as the schema's.)
        #[cfg(feature = "pragma_settings")]
        if loc != Loc::Temp
            && let Some(q) = label(loc)
        {
            self.trust_view(q, name, arena)?;
        }
        let of = |c: &crate::schema::Catalog, ca: &Arena| {
            c.find_view(ca, name)
                .map(|v| copy_vec(handle_bytes(ca, v.sql)))
        };
        let sql = match loc {
            Loc::Main => of(&self.catalog, &self.catalog_arena),
            Loc::Temp => self
                .temp
                .as_deref()
                .and_then(|c| of(&c.catalog, &c.catalog_arena)),
            Loc::Att(j) => self
                .attached
                .as_slice()
                .get(j)
                .and_then(|a| of(&a.conn.catalog, &a.conn.catalog_arena)),
            Loc::Nowhere => None,
        };
        let Some(sql) = sql else {
            return Err(Error::Unsupported);
        };
        let sql = sql.as_slice();
        let (ast, toks) =
            crate::sql::parser::parse_with_tokens::<S::Error>(sql, arena, self.lim())?;
        let Ast::CreateView { name: vh, .. } = &ast else {
            return Err(Error::Unsupported);
        };
        let t = toks.as_slice();
        let Some((cols_from, cols_to, body)) = super::temp::view_head(t, *vh, arena) else {
            return Err(Error::Unsupported);
        };
        let mut names = AVec::new();
        let mut ctes = AVec::new();
        let _ = ast_names(&ast, &mut names, &mut ctes);
        let mut quals: AVec<(usize, usize, AVec<u8>)> = AVec::new();
        for (k, (h, kind)) in names.iter().enumerate() {
            if matches!(kind, Kind::Qual | Kind::Func) {
                continue;
            }
            let n = handle_bytes(arena, *h);
            let Some(i) = tok_index(t, *h) else {
                return Err(Error::Unsupported);
            };
            let Some(at) = t.get(i).map(|x| x.offset) else {
                return Err(Error::Unsupported);
            };
            let sk = schema_tok(t, i);
            if sk.is_none() && is_cte(ctes.as_slice(), k, n, arena) {
                continue;
            }
            // A TEMP view's names bind as a statement's; another's to
            // its own database.
            let index = *kind == Kind::Index;
            let to = match (sk.and_then(|k| ident(t, k, arena)), loc) {
                (Some(q), _) => self.locate(Some(q), n, index).unwrap_or(Loc::Nowhere),
                (None, Loc::Temp) => self.locate(None, n, index).unwrap_or(Loc::Nowhere),
                (None, l) => l,
            };
            if !index && self.is_view_in(to, n) {
                // Read through its own CTE: the qualifier goes.
                self.view_cte(to, n, arena, views, depth + 1)?;
                views.clash |= names_cte(ctes.as_slice(), n, arena);
                let Some(cut) = read_cte(sql, t, (i, sk), (to, n), views.apart, arena) else {
                    return Err(Error::Unsupported);
                };
                quals.push(cut);
                continue;
            }
            if sk.is_some() {
                continue;
            }
            // (A name that binds the same way in the statement keeps its
            // text, which EXPLAIN QUERY PLAN shows, #99.)
            let viewed = |l: Loc| self.is_view_in(l, n);
            if !index
                && self.locate(None, n, false) == Ok(to)
                && !names_cte(views.user, n, arena)
                && !(viewed(Loc::Main)
                    || viewed(Loc::Temp)
                    || (0..self.attached.len()).any(|j| viewed(Loc::Att(j))))
            {
                continue;
            }
            if let Some(q) = label(to) {
                let mut w = super::alter::quoted(q);
                w.push(b'.');
                quals.push((at, at, w));
            }
        }
        let mut out = cte_name(loc, name, views.apart);
        out.extend_from_slice(sql.get(cols_from..cols_to).unwrap_or_default());
        out.extend_from_slice(b"AS (");
        for q in quals.as_mut_slice().iter_mut() {
            q.0 = q.0.saturating_sub(body);
            q.1 = q.1.saturating_sub(body);
        }
        out.extend_from_slice(edit(sql.get(body..).unwrap_or_default(), &mut quals).as_slice());
        // (The body may end in a `--` comment.)
        out.extend_from_slice(b"\n)");
        views.list.push((loc, copy_vec(name), out));
        Ok(())
    }

    /// Refuse view `db`.`name` when it, or a view it reads, uses a
    /// function or virtual table the schema is not trusted with
    /// (`trust`), which its expansion finds.
    #[cfg(feature = "pragma_settings")]
    fn trust_view(&self, db: &[u8], name: &[u8], arena: &Arena) -> Result<(), S::Error> {
        let mut sql = copy_vec(b"SELECT * FROM ");
        sql.extend_from_slice(super::alter::quoted(db).as_slice());
        sql.push(b'.');
        sql.extend_from_slice(super::alter::quoted(name).as_slice());
        let ast = crate::sql::parse::<S::Error>(sql.as_slice(), arena, self.lim())?;
        match self.expand_ast(arena, &ast) {
            Err(
                e @ Error::Schema {
                    kind: SchemaKind::UnsafeFunction | SchemaKind::UnsafeVirtualTable,
                },
            ) => Err(e),
            // (Any other error is the statement's to find.)
            _ => Ok(()),
        }
    }

    /// Route a CREATE TRIGGER that involves an attached database: one
    /// named `aux.tr` lives there (its ON table must be there too);
    /// a main or TEMP trigger may not name another database's table.
    #[cfg(feature = "triggers")]
    fn route_trigger(
        &self,
        ct: &crate::sql::ast::CreateTrigger,
        temp_kw: bool,
        t: &[Token],
        src: &[u8],
        arena: &Arena,
    ) -> Result<Option<AttRoute>, S::Error> {
        let nk = tok_index(t, ct.name).and_then(|i| schema_tok(t, i));
        let tk = tok_index(t, ct.table).and_then(|i| schema_tok(t, i));
        let nq = nk.and_then(|k| ident(t, k, arena));
        let tq = tk.and_then(|k| ident(t, k, arena));
        let n_att = nq.and_then(|q| self.att_index(q));
        // (An ON table of no database: main has none of that name.)
        if let Some(q) = tq
            && nq.is_none()
            && !temp_kw
            && self.att_index(q).is_none()
            && !eq_ci(q, b"main")
            && !eq_ci(q, b"temp")
        {
            return Err(cross_ref(arena, "trigger", ct.name, q));
        }
        let t_att = tq.and_then(|q| self.att_index(q));
        if let Some(q) = nq
            && n_att.is_none()
            && !eq_ci(q, b"main")
            && !eq_ci(q, b"temp")
        {
            return Err(unknown_db(arena, q));
        }
        let Some(i) = n_att else {
            let temp = temp_kw || nq.is_some_and(|q| eq_ci(q, b"temp"));
            // A main or TEMP trigger on an attached table.
            if let (Some(_), Some(q)) = (t_att, tq) {
                // (v0.17, #96: the TEMP database's, `route_lexed`.)
                if temp {
                    #[cfg(feature = "temp_triggers")]
                    return Ok(None);
                    #[cfg(not(feature = "temp_triggers"))]
                    return Err(Error::Unsupported);
                }
                return Err(cross_ref(arena, "trigger", ct.name, q));
            }
            // A main trigger (not one on a TEMP table, which is the
            // temp database's) may name only main's objects, in its
            // WHEN clause as in its body (v0.16 review fix).
            let on_temp = tq.is_some_and(|q| eq_ci(q, b"temp"))
                || (tq.is_none()
                    && !nq.is_some_and(|q| eq_ci(q, b"main"))
                    && self.temp_has(handle_bytes(arena, ct.table), false));
            if !temp
                && !on_temp
                && let Some(q) = trigger_reaches::<S::Error>(ct, src, arena, self.lim(), b"main")
            {
                return Err(cross_ref(arena, "trigger", ct.name, q));
            }
            return Ok(None);
        };
        if temp_kw {
            return Err(says!(
                arena,
                UnknownDatabase,
                "temporary trigger may not have qualified name"
            ));
        }
        if let Some(q) = tq
            && t_att != Some(i)
        {
            return Err(cross_ref(arena, "trigger", ct.name, q));
        }
        // The WHEN clause and the body may not name another database
        // (the pin's "trigger X cannot reference objects in database
        // Y"; v0.16 review fix: the WHEN clause was not checked).
        let own = self
            .attached
            .as_slice()
            .get(i)
            .map_or(&[][..], |a| a.name.as_slice());
        if let Some(q) = trigger_reaches::<S::Error>(ct, src, arena, self.lim(), own) {
            return Err(cross_ref(arena, "trigger", ct.name, q));
        }
        let mut cuts = AVec::new();
        if let Some(k) = nk
            && let (Some(a), Some(b)) = (t.get(k), t.get(k + 2))
        {
            cuts.push((a.offset, b.offset));
        }
        Ok(Some(AttRoute::On(Box::new(OnRoute {
            db: i,
            sql: apply_cuts(src, &mut cuts),
            ext: AVec::new(),
            lock: true,
            #[cfg(feature = "indexes")]
            whole: None,
        }))))
    }

    /// The external sources' columns, installed in attached database
    /// `db` for its next prepare (rows `None`) or execution.
    pub(super) fn ext_tabs(&self, reqs: &[ExtReq]) -> Result<AVec<ExtTab>, S::Error> {
        let mut out = AVec::new();
        for r in reqs {
            #[cfg(feature = "vtab_db")]
            if r.is_fed() {
                continue;
            }
            let n = r.name.as_slice();
            let meta = match r.db {
                0 => table_meta(self, n),
                1 => self.temp.as_deref().and_then(|c| table_meta(c, n)),
                d => self
                    .attached
                    .as_slice()
                    .get(usize::from(d).saturating_sub(2))
                    .and_then(|a| table_meta(&a.conn, n)),
            };
            let Some(mut m) = meta else {
                return Err(Error::Schema {
                    kind: SchemaKind::UnknownTable,
                });
            };
            m.schema = r.schema.clone();
            m.db = r.db;
            m.keep = r.keep;
            #[cfg(feature = "foreign_keys")]
            {
                m.free = r.free;
            }
            m.dbname = copy_vec(match r.db {
                0 => &b"main"[..],
                1 => b"temp",
                d => self
                    .attached
                    .as_slice()
                    .get(usize::from(d).saturating_sub(2))
                    .map_or(&[][..], |a| a.name.as_slice()),
            });
            out.push(m);
        }
        Ok(out)
    }

    /// Inside a transaction, lock every attached database whose
    /// tables a statement of main reads (`ext`) against DETACH
    /// (`Attached::used`).
    pub(super) fn lock_ext(&self) {
        if !self.explicit_txn || self.alias.is_some() || self.is_temp {
            return;
        }
        for e in self.ext.borrow().iter() {
            if let Some(a) = self
                .attached
                .as_slice()
                .get(usize::from(e.db).wrapping_sub(2))
            {
                a.used.set(true);
            }
        }
    }

    /// Every row of table `name` of database `db` (main's numbering).
    pub(super) async fn ext_rows(&mut self, db: u8, name: &[u8]) -> Result<Rows, S::Error> {
        #[cfg(feature = "attach_index")]
        if self.alias.is_some() || self.is_temp {
            return match self.lent_mut(db) {
                Some(c) => table_rows(c, name).await.map_err(super::temp::mem_err),
                None => Err(Error::Schema {
                    kind: SchemaKind::UnknownTable,
                }),
            };
        }
        match db {
            0 => {
                let f: Boxed<'_, Result<Rows, S::Error>> = Box::pin(table_rows(self, name));
                f.await
            }
            1 => match self.temp.as_deref_mut() {
                Some(c) => table_rows(c, name).await.map_err(super::temp::mem_err),
                None => Err(Error::Schema {
                    kind: SchemaKind::UnknownTable,
                }),
            },
            d => {
                let i = usize::from(d).saturating_sub(2);
                if self.explicit_txn
                    && let Some(a) = self.attached.as_mut_slice().get_mut(i)
                {
                    a.used.set(true);
                }
                match self.attached.as_mut_slice().get_mut(i) {
                    Some(a) => {
                        let f: Boxed<'_, Result<Rows, S::Error>> =
                            Box::pin(table_rows(&mut a.conn, name));
                        f.await
                    }
                    None => Err(Error::Schema {
                        kind: SchemaKind::UnknownTable,
                    }),
                }
            }
        }
    }

    /// A FROM source of another database (see the module docs): the
    /// index of its `ExtTab`, registered on main as the planner meets
    /// it, given by main to an attached database. `None` for a source
    /// of this database (or the TEMP database's, which main reads
    /// through `plan_temp_source`).
    pub(super) fn ext_source(
        &self,
        s: &crate::sql::FromSource,
        arena: &Arena,
    ) -> Result<Option<usize>, S::Error> {
        let name = handle_bytes(arena, s.table);
        let schema = s.schema.map(|h| handle_bytes(arena, h));
        let unknown = || {
            Err(Error::Schema {
                kind: SchemaKind::UnknownTable,
            })
        };
        if self.alias.is_some() || self.is_temp {
            let ext = self.ext.borrow();
            let k = ext.iter().position(|e| {
                eq_ci(e.name.as_slice(), name)
                    && match (&e.schema, schema) {
                        (None, None) => true,
                        (Some(a), Some(b)) => eq_ci(a.as_slice(), b),
                        _ => false,
                    }
            });
            if k.is_some() {
                return Ok(k);
            }
            // Its own qualifier (a stored view's `aux.t`) and `main.`
            // are this database's; any other names none of its tables.
            if let Some(q) = schema
                && !eq_ci(q, b"main")
                && !(self.is_temp && eq_ci(q, b"temp"))
                && !self.alias.as_ref().is_some_and(|a| eq_ci(a.as_slice(), q))
            {
                return unknown();
            }
            return Ok(None);
        }
        let i =
            match schema {
                Some(q) if eq_ci(q, b"main") || eq_ci(q, b"temp") => return Ok(None),
                Some(q) => match self.att_index(q) {
                    Some(i) => i,
                    None => return unknown(),
                },
                // A main view's or trigger's name is main's (the
                // expander marked it qualified, `fix_main`).
                None if s.qualified => return Ok(None),
                None => {
                    let ca = &self.catalog_arena;
                    if self.temp_has(name, false)
                        || self.catalog.find_readable(ca, name).is_some()
                        || self.catalog.find_view(ca, name).is_some()
                    {
                        return Ok(None);
                    }
                    match self.attached.iter().position(|a| {
                        a.conn.catalog.taken(&a.conn.catalog_arena, name) == Some(false)
                    }) {
                        Some(i) => i,
                        None => return Ok(None),
                    }
                }
            };
        let Some(a) = self.attached.as_slice().get(i) else {
            return unknown();
        };
        let Some(mut m) = table_meta(&a.conn, name) else {
            if a.conn
                .catalog
                .find_view(&a.conn.catalog_arena, name)
                .is_some()
            {
                // An attached view read by a statement of another
                // database is not expanded here.
                return Err(Error::Unsupported);
            }
            return unknown();
        };
        m.schema = schema.map(copy_vec);
        m.db = u8::try_from(i + 2).unwrap_or(u8::MAX);
        let mut ext = self.ext.borrow_mut();
        ext.push(m);
        Ok(Some(ext.len() - 1))
    }

    /// Whether FROM name `s` is another database's table (v0.17): one
    /// qualified with another database's name. (On an attached or the
    /// TEMP database the router cut this database's own qualifiers and
    /// qualified another's same-named table.)
    pub(super) fn foreign_from(&self, s: &crate::sql::FromSource, arena: &Arena) -> bool {
        let own = self.alias.is_none() && !self.is_temp;
        s.schema
            .is_some_and(|q| !own || !eq_ci(handle_bytes(arena, q), b"main"))
    }

    /// Plan external source `k` (`ext_source`) as a FROM source.
    pub(super) fn plan_ext_source(
        &self,
        s: &crate::sql::FromSource,
        k: usize,
        arena: &Arena,
        descs: &mut AVec<crate::query::SourceDesc>,
        plans: &mut AVec<super::SourcePlan>,
    ) -> Result<usize, S::Error> {
        let ext = self.ext.borrow();
        let Some(e) = ext.as_slice().get(k) else {
            return Err(Error::Unsupported);
        };
        // `INDEXED BY` names an index of that database, which this
        // read does not use (its rows come in rowid order).
        let qual = match s.alias {
            Some(a) => copy_vec(handle_bytes(arena, a)),
            None => copy_vec(handle_bytes(arena, s.table)),
        };
        let mut desc =
            crate::query::SourceDesc::new(qual, e.cols.clone(), e.rowid_alias, e.has_rowid);
        desc.kind = s.kind;
        desc.colls = e.colls.clone();
        // A three-part name reaches an attached database's table on
        // main by that database's name.
        if self.alias.is_none() && !self.is_temp {
            if e.db >= 2 {
                desc.db = e.db.saturating_add(2);
                if let Some(a) = self.attached.as_slice().get(usize::from(e.db) - 2) {
                    desc.dbname = a.name.clone();
                }
            }
        } else {
            // Handed over by main (v0.17): reached by its database's
            // name, never by this database's own.
            desc.db = e.db.saturating_add(4);
            desc.dbname = e.dbname.clone();
        }
        descs.push(desc);
        let mut affs = AVec::new();
        let mut defaults = AVec::new();
        for (_, a) in e.cols.iter() {
            affs.push(*a);
            defaults.push(OwnedValue::Null);
        }
        // Read by a statement of main (v0.17, `expr_index`): a rowid
        // table is planned with its own database's catalog and read
        // through its own pager (`Connection::owner`), so its row
        // decoding needs the table's defaults and generated columns.
        #[cfg_attr(not(feature = "expr_index"), allow(unused_mut))]
        let (mut root, mut gcols) = (0, None);
        #[cfg(feature = "expr_index")]
        let mut hint = crate::query::Hint::Any;
        #[cfg(feature = "expr_index")]
        {
            let (n, w) = (e.name.as_slice(), e.cols.len());
            let own = self.alias.is_none() && !self.is_temp;
            let at = if own {
                match self
                    .attached
                    .as_slice()
                    .get(usize::from(e.db).wrapping_sub(2))
                {
                    Some(a) => placed(&a.conn, n, w, s.indexed, arena)?,
                    None => None,
                }
            } else {
                #[cfg(not(feature = "attach_index"))]
                {
                    None
                }
                #[cfg(feature = "attach_index")]
                match self.reach(e.db) {
                    Some(super::xindex::Own::Temp(c)) => {
                        placed(c, n, w, s.indexed, arena).map_err(super::temp::mem_err)?
                    }
                    Some(super::xindex::Own::Db(c)) => placed(c, n, w, s.indexed, arena)?,
                    None => None,
                }
            };
            if let Some(p) = at {
                (root, defaults, hint, gcols) = p;
            }
        }
        plans.push(super::SourcePlan {
            #[cfg(feature = "explain")]
            eqp: Default::default(),
            root,
            kind: s.kind,
            on: None,
            rowid_alias: e.rowid_alias,
            ncols: e.cols.len(),
            affs,
            defaults,
            derived: None,
            gcols,
            rec: 0,
            #[cfg(any(feature = "json", feature = "vtab"))]
            tvf: 0,
            #[cfg(any(feature = "json", feature = "vtab"))]
            tvf_dead: AVec::new(),
            #[cfg(feature = "vtab")]
            vt: None,
            #[cfg(feature = "expr_index")]
            access: None,
            #[cfg(feature = "expr_index")]
            hint,
            temp: true,
            ext: u16::try_from(k + 1).unwrap_or(u16::MAX),
            #[cfg(feature = "planner")]
            exists: false,
            #[cfg(feature = "planner")]
            vclause: false,
            #[cfg(feature = "planner")]
            unmatched: None,
            #[cfg(feature = "planner")]
            nullable: false,
        });
        Ok(e.cols.len())
    }

    /// Column `c` of external source `ext` (1-based): its name and
    /// declared type (CREATE TABLE ... AS SELECT).
    pub(super) fn ext_col(&self, ext: u16, c: usize) -> Option<(AVec<u8>, AVec<u8>)> {
        let x = self.ext.borrow();
        let e = x.as_slice().get(usize::from(ext).checked_sub(1)?)?;
        Some((
            e.cols.as_slice().get(c)?.0.clone(),
            e.decls.as_slice().get(c)?.clone(),
        ))
    }

    /// Give the attached databases the connection's settings (as
    /// `sync_temp` does for the TEMP database).
    pub(super) fn sync_att(&mut self) {
        let (p, like) = (&self.prag, self.env.case_like.get());
        #[cfg(feature = "utf16")]
        let enc = self.pager.text_enc();
        for a in self.attached.as_mut_slice().iter_mut() {
            let c = &mut a.conn;
            c.prag.foreign_keys = p.foreign_keys;
            c.prag.recursive_triggers = p.recursive_triggers;
            c.prag.ignore_checks = p.ignore_checks;
            #[cfg(feature = "vtab_db")]
            {
                c.prag.writable_schema = p.writable_schema;
            }
            c.prag.busy_timeout = p.busy_timeout;
            #[cfg(feature = "locking")]
            {
                c.pager.share.busy = self.pager.share.busy.clone();
            }
            c.prag.like_redefined = p.like_redefined;
            c.env.case_like.set(like);
            #[cfg(feature = "utf16")]
            if c.pager.text_enc() != enc && c.pager.enc_open() {
                c.set_text_enc(enc);
            }
        }
    }

    /// Apply a transaction statement that succeeded on main to every
    /// attached database too; once no transaction is open, none of
    /// them counts as used.
    pub(super) async fn mirror_att(&mut self, sql: &[u8]) {
        #[cfg(all(feature = "vtab_db", feature = "fts5"))]
        let mut tally = super::vtab_db::Tally::new(&self.env);
        for a in self.attached.as_mut_slice().iter_mut() {
            #[cfg(all(feature = "vtab_db", feature = "fts5"))]
            tally.enter(&a.conn.env);
            let r: Boxed<'_, Result<(), S::Error>> = Box::pin(run_on(&mut a.conn, sql));
            let _ = r.await;
            #[cfg(all(feature = "vtab_db", feature = "fts5"))]
            tally.leave(&a.conn.env);
        }
        #[cfg(all(feature = "vtab_db", feature = "fts5"))]
        tally.apply(&self.env);
        self.att_txn_ended();
    }

    /// Run `sql` (a plain `ANALYZE` / `REINDEX` of main;
    /// `Statement::step_maint`) on every attached database, in attach
    /// order. Each one counts as used by an open transaction.
    pub(super) async fn maint_attached(&mut self, sql: &[u8]) -> Result<(), S::Error> {
        if self.alias.is_some() || self.is_temp {
            return Ok(());
        }
        let txn = self.explicit_txn;
        for a in self.attached.as_mut_slice().iter_mut() {
            if txn {
                a.used.set(true);
            }
            let r: Boxed<'_, Result<(), S::Error>> = Box::pin(run_on(&mut a.conn, sql));
            r.await?;
        }
        Ok(())
    }

    /// Forget which attached databases the transaction used, when none
    /// is open.
    pub(super) fn att_txn_ended(&mut self) {
        if !self.explicit_txn {
            for a in self.attached.as_mut_slice().iter_mut() {
                a.used.set(false);
            }
        }
    }

    /// Plan ATTACH / DETACH: the operands are resolved against no
    /// table (subqueries allowed), evaluated when it runs.
    pub(super) fn plan_attach(&self, arena: &Arena, ast: &Ast) -> Result<Plan, S::Error> {
        use crate::query::{ScopeGroup, resolve_plain};
        let res = |e: &Expr| -> Result<RExpr, S::Error> {
            let cur = ScopeGroup::new(AVec::new(), AVec::new(), 0);
            let mut planner = self.sub_planner(arena);
            let re = resolve_plain::<S::Error>(e, arena, &cur, &[], &mut planner)?;
            Ok(re)
        };
        let p = match ast {
            Ast::Attach { file, name, key } => AttachPlan {
                file: Some(res(file)?),
                name: res(name)?,
                key: match key {
                    Some(k) => Some(res(k)?),
                    None => None,
                },
            },
            Ast::Detach { name } => AttachPlan {
                file: None,
                name: res(name)?,
                key: None,
            },
            _ => return Err(Error::Unsupported),
        };
        Ok(Plan::Attach(Box::new(p)))
    }

    /// ATTACH `file` AS `name` (the pin's checks in its order: the
    /// limit, the name, then the open and the encoding).
    async fn attach_db(&mut self, file: &[u8], name: &[u8]) -> Result<(), S::Error> {
        if self.attached.len() >= MAX_ATTACHED {
            return Err(Error::Schema {
                kind: SchemaKind::TooManyAttached,
            });
        }
        if eq_ci(name, b"main") || eq_ci(name, b"temp") || self.att_index(name).is_some() {
            return Err(says!(
                self.env.notes,
                DatabaseInUse,
                "database {} is already in use",
                Nm(name)
            ));
        }
        let target = if file.is_empty() {
            AttachTarget::Temporary
        } else if file == b":memory:" {
            AttachTarget::Memory
        } else {
            AttachTarget::File(file)
        };
        let storage = match self.attach_hook.as_mut() {
            Some(h) => h(target),
            None => self.pager.storage().open_attached(target),
        };
        let Some(storage) = storage else {
            return Err(says!(
                self.env.notes,
                CannotOpenDatabase,
                "unable to open database: {}",
                Nm(file)
            ));
        };
        // A file this connection already has open is refused: two
        // pagers over one file would each cache pages the other
        // changes (the pin shares one; hipp has no shared cache).
        // Locks keep them apart (`locking`), as they do on the pin,
        // where each name is a connection to the file of its own.
        let f = storage.file_name();
        #[cfg(feature = "locking")]
        let locked = storage.locks().is_some();
        #[cfg(not(feature = "locking"))]
        let locked = false;
        if !locked
            && !f.is_empty()
            && (f == self.pager.storage().file_name()
                || self
                    .attached
                    .iter()
                    .any(|a| a.conn.pager.storage().file_name() == f))
        {
            return Err(Error::Unsupported);
        }
        let open: Boxed<'_, Result<Connection<S>, S::Error>> =
            Box::pin(Connection::open(storage, self.cfg.clone()));
        let mut c = open.await?;
        c.alias = Some(copy_vec(name));
        // (Never a number an earlier one had: a TEMP trigger on its
        // table stays on that one's, v0.17, #96.)
        #[cfg(feature = "temp_triggers")]
        {
            self.last_db_id += 1;
            c.db_id = self.last_db_id;
        }
        // Its errors surface as this connection's (v0.17, #54).
        c.env.notes = self.env.notes.clone();
        #[cfg(feature = "pragma_settings")]
        {
            c.env.flags = self.env.flags.clone();
        }
        // v0.17: `query_only` holds there; it takes the default
        // locking mode (`journal_modes`).
        c.set_query_only(self.prag.query_only);
        #[cfg(feature = "journal_modes")]
        c.pager.locking_mode(Some(self.prag.lock_exclusive)).await;
        // The pin's rule: an attached database stores text as main
        // does; an empty one takes main's encoding.
        #[cfg(feature = "utf16")]
        {
            let enc = self.pager.text_enc();
            if c.pager.text_enc() != enc {
                if !c.pager.enc_open() {
                    return Err(Error::Schema {
                        kind: SchemaKind::AttachEncoding,
                    });
                }
                c.set_text_enc(enc);
            }
        }
        // A database attached inside a transaction joins it.
        if self.explicit_txn {
            let marks = self.pager.sp_marks();
            let mut script: AVec<AVec<u8>> = AVec::new();
            if !marks.as_slice().first().is_some_and(|m| m.1) {
                script.push(copy_vec(b"BEGIN"));
            }
            for (n, _) in marks.iter() {
                if let Some(n) = n {
                    let mut s = copy_vec(b"SAVEPOINT ");
                    s.extend_from_slice(super::alter::quoted(n.as_slice()).as_slice());
                    script.push(s);
                }
            }
            for s in script.iter() {
                let r: Boxed<'_, Result<(), S::Error>> = Box::pin(run_on(&mut c, s.as_slice()));
                r.await?;
            }
        }
        self.attached.push(Attached {
            name: copy_vec(name),
            conn: Box::new(c),
            used: core::cell::Cell::new(false),
        });
        self.sync_att();
        Ok(())
    }

    /// Close every attached database (`Connection::close`).
    pub(super) async fn close_attached(&mut self) {
        while let Some(a) = self.attached.pop() {
            let close: Boxed<'_, Result<(), S::Error>> = Box::pin(a.conn.close());
            let _ = close.await;
        }
    }

    /// DETACH `name`.
    async fn detach_db(&mut self, name: &[u8]) -> Result<(), S::Error> {
        let Some(i) = self.att_index(name) else {
            let fixed = eq_ci(name, b"main") || (eq_ci(name, b"temp") && self.temp.is_some());
            // The pin's message names the database (v0.17, #54).
            let (what, kind): (&[u8], _) = if fixed {
                (b"cannot detach database ", SchemaKind::CannotDetach)
            } else {
                (b"no such database: ", SchemaKind::NoSuchDatabase)
            };
            self.env.notes.note(kind, &[what, name]);
            return Err(Error::Schema {
                kind: if fixed {
                    SchemaKind::CannotDetach
                } else {
                    SchemaKind::NoSuchDatabase
                },
            });
        };
        if self
            .attached
            .as_slice()
            .get(i)
            .is_some_and(|a| a.used.get() || a.conn.pager.in_txn())
        {
            return Err(Error::Schema {
                kind: SchemaKind::DatabaseLocked,
            });
        }
        if let Some(a) = self.attached.remove_at(i) {
            let close: Boxed<'_, Result<(), S::Error>> = Box::pin(a.conn.close());
            let _ = close.await;
        }
        Ok(())
    }

    /// COMMIT across databases (v0.16, `attach`), before main's own:
    /// every attached database's deferred foreign keys are checked
    /// first; when more than one rollback-journal database has a
    /// write transaction and main has a file name, the pin's
    /// super-journal makes the commit atomic — named
    /// `<main>-mjXXXXXX9XX`, listing each journal (NUL-terminated),
    /// synced; each journal then gets the pointer record at its end
    /// and its database is written and synced (phase one); deleting
    /// the super-journal is the commit point; then each journal goes
    /// (phase two). Otherwise each database commits on its own (main
    /// now, the attached ones as COMMIT reaches them), as the pin's
    /// simple case does.
    pub(super) async fn commit_all(&mut self) -> Result<(), S::Error> {
        if self.attached.is_empty() {
            return Ok(());
        }
        #[cfg(feature = "foreign_keys")]
        for a in self.attached.iter() {
            a.conn.fk_commit_check()?;
        }
        // What full-text tables hold goes into the same commit: after
        // phase one their files would lose it.
        #[cfg(feature = "fts5")]
        {
            self.fts_sync_all().await?;
            #[cfg(feature = "vtab_db")]
            let mut tally = super::vtab_db::Tally::new(&self.env);
            for a in self.attached.as_mut_slice().iter_mut() {
                #[cfg(feature = "vtab_db")]
                tally.enter(&a.conn.env);
                a.conn.fts_sync_all().await?;
                #[cfg(feature = "vtab_db")]
                tally.leave(&a.conn.env);
            }
            #[cfg(feature = "vtab_db")]
            tally.apply(&self.env);
        }
        // Every file is locked for the commit before any changes, so
        // that a reader in the way of one leaves all of them open.
        #[cfg(feature = "locking")]
        {
            self.pager.lock_commit().await?;
            for a in self.attached.as_mut_slice().iter_mut() {
                a.conn.pager.lock_commit().await?;
            }
        }
        let n = usize::from(self.pager.super_candidate())
            + self
                .attached
                .iter()
                .filter(|a| a.conn.pager.super_candidate())
                .count();
        let main_name = copy_vec(self.pager.storage().file_name());
        if n < 2 || main_name.is_empty() {
            return Ok(());
        }
        // The super-journal's name: main's file name, `-mj`, six hex
        // digits, `9`, two more (the pin's `sqlite3VdbeCommit`).
        let mut name = AVec::new();
        let mut file = None;
        for _ in 0..100 {
            let r = self.pager.rand_u32();
            name = main_name.clone();
            name.extend_from_slice(b"-mj");
            let hex = |v: u32, n: usize, out: &mut AVec<u8>| {
                for k in (0..n).rev() {
                    let d = ((v >> (4 * k)) & 0xf) as u8;
                    out.push(if d < 10 { b'0' + d } else { b'A' + d - 10 });
                }
            };
            hex((r >> 8) & 0xff_ffff, 6, &mut name);
            name.push(b'9');
            hex(r & 0xff, 2, &mut name);
            match self
                .pager
                .storage_mut()
                .open_named(name.as_slice())
                .await
                .map_err(Error::Storage)?
            {
                // Storage without named files: no super-journal.
                None => return Ok(()),
                Some(f) if f.existed() => continue,
                Some(f) => {
                    file = Some(f);
                    break;
                }
            }
        }
        let Some(mut file) = file else {
            return Err(Error::Unsupported);
        };
        // Each journal's name, NUL-terminated, in database order.
        let mut body = AVec::new();
        if self.pager.super_candidate() {
            body.extend_from_slice(self.pager.journal_name().as_slice());
            body.push(0);
        }
        for a in self.attached.iter() {
            if a.conn.pager.super_candidate() {
                body.extend_from_slice(a.conn.pager.journal_name().as_slice());
                body.push(0);
            }
        }
        file.write_at(0, body.as_slice())
            .await
            .map_err(Error::Storage)?;
        file.sync().await.map_err(Error::Storage)?;
        // Phase one: the pointer, the journal synced, the database
        // written and synced, the journal kept.
        if self.pager.super_candidate() {
            self.pager.commit_phase_one(name.as_slice()).await?;
        }
        for a in self.attached.as_mut_slice().iter_mut() {
            if a.conn.pager.super_candidate() {
                a.conn.pager.commit_phase_one(name.as_slice()).await?;
            }
        }
        // The commit point.
        file.delete().await.map_err(Error::Storage)?;
        // Phase two: each journal deleted. Every attached database's
        // transaction is over (its savepoints went with phase two, so
        // the COMMIT / RELEASE that reaches it next finds none).
        self.pager.drive_commit().await?;
        for a in self.attached.as_mut_slice().iter_mut() {
            a.conn.pager.drive_commit().await?;
            a.conn.pager.sp_clear();
            a.conn.explicit_txn = false;
        }
        Ok(())
    }
}

impl<S: Storage> Connection<S> {
    /// Mark the table `whole` copies, the only one database `db` is handed.
    #[cfg(feature = "indexes")]
    fn mark_whole(&self, whole: &Option<super::xfer::Whole>, db: usize, ext: &mut [ExtReq]) {
        use super::xfer::Rowwise;
        if let ([r], Some(w)) = (ext, whole) {
            let how = self.kept_att(w, db, r.db, r.name.as_slice());
            r.keep = how == Some(Rowwise::Keep);
            #[cfg(feature = "foreign_keys")]
            {
                r.free = how == Some(Rowwise::Free);
            }
        }
    }

    /// Prepare a statement routed to an attached database: prepared
    /// there now (its errors are prepare errors, as on the pin) and
    /// again when it runs.
    pub(super) async fn prepare_att(&mut self, r: OnRoute) -> Result<Plan, S::Error> {
        let OnRoute {
            db,
            sql,
            #[cfg_attr(not(feature = "indexes"), allow(unused_mut))]
            mut ext,
            lock,
            #[cfg(feature = "indexes")]
            whole,
        } = r;
        self.sync_att();
        #[cfg(feature = "indexes")]
        self.mark_whole(&whole, db, ext.as_mut_slice());
        let Ok(text) = core::str::from_utf8(sql.as_slice()) else {
            return Err(Error::Unsupported);
        };
        // A TEMP trigger's statement is prepared as one there too
        // (v0.17, #57), and a statement that fires TEMP triggers in
        // main's place, where it finds them (#96), or reads a
        // table-valued function that answers from main.
        #[cfg(feature = "temp_triggers")]
        let nest = self.xdb_nest();
        #[cfg(feature = "temp_triggers")]
        macro_rules! nested {
            ($c:expr, $f:expr) => {{
                let e = nest.map(|n| super::trigger::xdb::xdb_enter($c, n, None));
                let w = $f;
                if let Some(e) = e {
                    super::trigger::xdb::xdb_leave($c, e);
                }
                w
            }};
        }
        #[cfg(not(feature = "temp_triggers"))]
        macro_rules! nested {
            ($c:expr, $f:expr) => {
                $f
            };
        }
        if db == TEMP_DB {
            self.sync_temp();
        }
        #[cfg(feature = "temp_triggers")]
        if self.att_crosses(db, sql.as_slice()).0 {
            let mut lent = self.lend_names(ext.as_slice(), false).await?;
            let g = super::trigger::xdb::RotIn::new(self, db);
            let c = &mut *g.0;
            let width = nested!(c, {
                let f: Boxed<'_, Result<usize, S::Error>> = Box::pin(width_on(c, &mut lent, text));
                f.await
            });
            drop(g);
            return Ok(Plan::Att(Box::new(AttPlan {
                db,
                sql,
                width: width?,
                ext,
                lock,
                #[cfg(feature = "indexes")]
                whole,
            })));
        }
        // (Beside main, which computes its table-valued functions.)
        #[cfg(feature = "temp_triggers")]
        if db == TEMP_DB && self.temp_main_fn(sql.as_slice()) {
            let mut lent = self.lend_beside(ext.as_slice(), false).await?;
            let (link, t) = (lent.link(), alloc::string::String::from(text));
            let f: Boxed<'_, _> = Box::pin(super::trigger::xdb::on_temp(self, link, |c| {
                Box::pin(async move { nested!(c, width_on(c, &mut lent, &t).await) })
            }));
            let (width, lost) = f.await?;
            let width = width.map_err(|e| lost.unwrap_or(super::temp::mem_err(e)))?;
            return Ok(Plan::Att(Box::new(AttPlan {
                db,
                sql,
                width,
                ext,
                lock,
                #[cfg(feature = "indexes")]
                whole,
            })));
        }
        let mut lent = self.lend_tabs(ext.as_slice(), false).await?;
        // (The route exists only while its database does.)
        let Some((target, mut host)) = self.apart(db, &lent) else {
            return Err(Error::Unsupported);
        };
        let mut width = Err(Error::Unsupported);
        let served = host
            .serve(Box::pin(async {
                width = match target {
                    Target::Temp(c) => {
                        nested!(c, width_on(c, &mut lent, text).await).map_err(super::temp::mem_err)
                    }
                    Target::Att(c) => nested!(c, width_on(c, &mut lent, text).await),
                };
            }))
            .await;
        served?;
        Ok(Plan::Att(Box::new(AttPlan {
            db,
            sql,
            width: width?,
            ext,
            lock,
            #[cfg(feature = "indexes")]
            whole,
        })))
    }
}

/// `Plan::Att`'s database `db` for the TEMP database (v0.17: a TEMP
/// write reading other databases runs there, handed their tables).
pub(super) const TEMP_DB: usize = usize::MAX;

/// The result width of `text` prepared on `c` with other databases'
/// tables `lent`.
async fn width_on<T: Storage>(
    c: &mut Connection<T>,
    lent: &mut Lent,
    text: &str,
) -> Result<usize, T::Error> {
    lent.install(c);
    let r = {
        let prep: Boxed<'_, Result<Statement<'_, T>, T::Error>> = Box::pin(c.prepare(text));
        prep.await.map(|st| st.column_count())
    };
    super::far::give_back(c);
    r
}

/// What a routed statement left: its rows and rowids, the
/// connection's `last_insert_rowid()` / `changes()`, the changes it
/// added to `total_changes()`, and whether it ended the database's
/// transaction.
pub(super) struct Ran {
    rows: AVec<AVec<OwnedValue>>,
    rowids: AVec<Option<i64>>,
    last: i64,
    changes: i64,
    added: i64,
    ended: bool,
}

/// Run `text` to its end on `c` with other databases' tables `lent`
/// and bindings `binds`, starting from the main connection's
/// `last` / `changes`.
pub(super) async fn run_routed<T: Storage>(
    c: &mut Connection<T>,
    text: &str,
    lent: Option<&mut Lent>,
    binds: &[OwnedValue],
    (last, changes, total): (i64, i64, i64),
) -> (Ran, Result<(), T::Error>) {
    let in_txn = c.explicit_txn;
    c.env.last_rowid.set(last);
    c.env.changes.set(changes);
    // (A program or expression there reads the connection's count.)
    c.env.total_changes.set(total);
    #[cfg(feature = "foreign_keys")]
    {
        c.fk.free = false;
    }
    if let Some(l) = lent {
        l.install(c);
    }
    let mut rows = AVec::new();
    let mut rowids = AVec::new();
    let r = async {
        let prep: Boxed<'_, Result<Statement<'_, T>, T::Error>> = Box::pin(c.prepare(text));
        let mut st = prep.await?;
        #[cfg(feature = "params")]
        for (i, v) in binds.iter().enumerate() {
            st.bind_value(i + 1, v.as_value())?;
        }
        let _ = binds;
        loop {
            let step: Boxed<'_, Result<Step, T::Error>> = Box::pin(st.step());
            match step.await {
                Ok(Step::Done) => return Ok::<(), Error<T::Error>>(()),
                Ok(_) => {}
                Err(e) => {
                    #[cfg(feature = "temp_triggers")]
                    st.note_program_failure(&e);
                    return Err(e);
                }
            }
            rows.push(st.current.clone());
            rowids.push(st.current_rowid);
        }
    }
    .await;
    super::far::give_back(c);
    let ran = Ran {
        rows,
        rowids,
        last: c.env.last_rowid.get(),
        changes: c.env.changes.get(),
        added: c.env.total_changes.get().saturating_sub(total),
        ended: in_txn && !c.explicit_txn,
    };
    (ran, r)
}

impl<S: Storage> Connection<S> {
    /// `run_routed` on database `db` (an attached one or `TEMP_DB`),
    /// which was lent `lent`, while the others answer its page
    /// requests.
    pub(super) async fn run_lent(
        &mut self,
        db: usize,
        text: &str,
        lent: &mut Lent,
        binds: &[OwnedValue],
        counts: (i64, i64, i64),
    ) -> Result<(Ran, Result<(), S::Error>), S::Error> {
        let Some((target, mut host)) = self.apart(db, lent) else {
            return Err(Error::Unsupported);
        };
        let mut out = None;
        let served = host
            .serve(Box::pin(async {
                out = Some(match target {
                    Target::Temp(c) => {
                        let (ran, r) = run_routed(c, text, Some(lent), binds, counts).await;
                        (ran, r.map_err(super::temp::mem_err))
                    }
                    Target::Att(c) => run_routed(c, text, Some(lent), binds, counts).await,
                });
            }))
            .await;
        let Some((ran, r)) = out else {
            return Err(Error::Unsupported);
        };
        // (A page that could not be read is the statement's error.)
        Ok((ran, served.and(r)))
    }
}

/// `run_routed` of a read-only statement on `c`, perhaps from inside
/// another statement (v0.17, `pragma_integrity_check`): the WITHOUT
/// ROWID row handles the outer statement holds in `c`'s pager survive
/// the statement's prepare.
async fn run_kept<T: Storage>(c: &mut Connection<T>, text: &str) -> (Ran, Result<(), T::Error>) {
    #[cfg(feature = "without_rowid")]
    let kept = c.pager.wr.take_handles();
    let env = &c.env;
    let counts = (
        env.last_rowid.get(),
        env.changes.get(),
        env.total_changes.get(),
    );
    let r = run_routed(c, text, None, &[], counts).await;
    #[cfg(feature = "without_rowid")]
    c.pager.wr.put_handles(kept);
    r
}

impl<S: Storage> Statement<'_, S> {
    /// Run a statement routed to an attached database (or, v0.17, to
    /// the TEMP database with other databases' tables): all of it at
    /// the first step, its rows kept to serve (as `step_temp`).
    pub(super) async fn step_att(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        if !self.query_loaded {
            let Plan::Att(p) = &self.plan else {
                return Err(Error::Unsupported);
            };
            #[cfg_attr(not(feature = "indexes"), allow(unused_mut))]
            let (db, sql, mut ext, lock) = (p.db, p.sql.clone(), p.ext.clone(), p.lock);
            #[cfg(feature = "indexes")]
            self.conn.mark_whole(&p.whole, db, ext.as_mut_slice());
            #[cfg(feature = "attach_index")]
            if self.conn.explicit_txn {
                let att = self.conn.attached.as_mut_slice();
                for r in ext.iter() {
                    if let Some(a) = att.get_mut(usize::from(r.db).wrapping_sub(2)) {
                        a.used.set(true);
                    }
                }
            }
            #[cfg(feature = "params")]
            let binds = self.binds.values.clone();
            #[cfg(not(feature = "params"))]
            let binds: AVec<OwnedValue> = AVec::new();
            self.conn.sync_att();
            let conn = &mut *self.conn;
            let (last, changes, total) = (
                conn.env.last_rowid.get(),
                conn.env.changes.get(),
                conn.env.total_changes.get(),
            );
            let Ok(text) = core::str::from_utf8(sql.as_slice()) else {
                return Err(Error::Unsupported);
            };
            if db == TEMP_DB {
                conn.sync_temp();
            } else if let Some(a) = conn.attached.as_slice().get(db) {
                if conn.explicit_txn && lock {
                    a.used.set(true);
                }
            } else {
                return Err(Error::Schema {
                    kind: SchemaKind::NoSuchDatabase,
                });
            }
            let counts = (last, changes, total);
            // A TEMP trigger's statement joins the firing statement's
            // transaction there (v0.17, #57); so does a write there
            // whose TEMP triggers reach other databases (#96:
            // `trigger::xdb`).
            #[cfg(feature = "temp_triggers")]
            let ((ran, r), top) = {
                let f: Boxed<'_, _> = Box::pin(super::trigger::xdb::routed(
                    conn,
                    db,
                    text,
                    ext.as_slice(),
                    binds,
                    counts,
                ));
                f.await?
            };
            #[cfg(not(feature = "temp_triggers"))]
            let (ran, r) = {
                let mut lent = conn.lend_tabs(ext.as_slice(), true).await?;
                conn.run_lent(db, text, &mut lent, binds.as_slice(), counts)
                    .await?
            };
            let env = &self.conn.env;
            env.last_rowid.set(ran.last);
            env.changes.set(ran.changes);
            env.total_changes.set(total.saturating_add(ran.added));
            #[cfg(all(feature = "vtab_db", feature = "fts5"))]
            self.conn.fts_spread(Some(last)).await?;
            // A failure that ended the attached database's transaction
            // (OR ROLLBACK, an I/O-class error) ends every database's.
            if r.is_err() && ran.ended && self.conn.explicit_txn {
                let _ = self.conn.pager.rollback().await;
                self.conn.explicit_txn = false;
                self.conn.mirror_temp(b"ROLLBACK").await;
                self.conn.mirror_att(b"ROLLBACK").await;
            }
            #[cfg(feature = "temp_triggers")]
            let r = match top {
                Some(keep) => self.cross_end(r, keep).await,
                None => r,
            };
            // The rows it gave before an error are served first, as
            // on its own database (review fix: `PRAGMA
            // aux.integrity_check` over a corrupt page lost its report).
            if let Err(e) = r {
                if ran.rows.is_empty() {
                    return Err(e);
                }
                #[cfg(feature = "temp_triggers")]
                self.conn.xdb_end(false).await?;
                self.deferred = Some(e);
            }
            self.query_rows = ran.rows;
            self.query_rowids = ran.rowids;
            self.query_loaded = true;
            self.query_pos = 0;
        }
        if self.query_pos >= self.query_rows.len() {
            self.phase = Phase::Done;
            self.current_rowid = None;
            if let Some(e) = self.deferred.take() {
                return Err(e);
            }
            return Ok(Step::Done);
        }
        self.current = self.query_rows.as_slice()[self.query_pos].clone();
        self.current_rowid = self.query_rowids.as_slice()[self.query_pos];
        self.query_pos += 1;
        self.phase = Phase::Running;
        Ok(Step::Row)
    }

    /// Run ATTACH / DETACH.
    pub(super) async fn step_attach(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        let Plan::Attach(p) = &self.plan else {
            return Err(Error::Unsupported);
        };
        let (file, name, key) = (p.file.clone(), p.name.clone(), p.key.clone());
        let empty = RowData::empty();
        let f = match &file {
            Some(f) => Some(value_text(&self.eval_row_sub(f, &empty).await?)),
            None => None,
        };
        let n = value_text(&self.eval_row_sub(&name, &empty).await?);
        if let Some(k) = &key {
            // The key is evaluated (its errors are the statement's)
            // and ignored, as by a pin built without encryption.
            let _ = self.eval_row_sub(k, &empty).await?;
        }
        match f {
            Some(f) => {
                let a: Boxed<'_, Result<(), S::Error>> =
                    Box::pin(self.conn.attach_db(f.as_slice(), n.as_slice()));
                a.await?
            }
            None => {
                let d: Boxed<'_, Result<(), S::Error>> =
                    Box::pin(self.conn.detach_db(n.as_slice()));
                d.await?
            }
        }
        self.phase = Phase::Done;
        Ok(Step::Done)
    }

    /// An unqualified `integrity_check` / `quick_check` (v0.17): main
    /// checked (`rows`), the pin goes on to the temp database and each
    /// attached one in order, under one error budget, and answers `ok`
    /// only when none reported anything. A table argument checks the
    /// one table found (routed there); `PRAGMA x.integrity_check` one
    /// database.
    ///
    /// `only` (v0.17, `pragma_integrity_check`): just the temp (0) or
    /// attached (1 + i) database, checking the one table named (the
    /// temp database's schema table is its `sqlite_master`).
    pub(super) async fn integrity_rest(
        &mut self,
        p: &super::pragma::PragmaPlan,
        quick: bool,
        rows: super::pragma::Rows,
        only: Option<(usize, Option<&[u8]>)>,
    ) -> Result<super::pragma::Rows, S::Error> {
        // Unqualified, the pin's check opens the temp database, a
        // table's check too (review fix: `PRAGMA database_list`
        // lacked it afterwards).
        if self.conn.alias.is_none()
            && !self.conn.is_temp
            && only.is_none_or(|o| o.0 == 0 || !p.main_only)
        {
            let open: Boxed<'_, Result<_, S::Error>> = Box::pin(self.conn.temp_conn());
            open.await?;
        }
        let mut mx: i64 = 100;
        if only.is_none()
            && let Some(a) = &p.arg
        {
            let s = a.as_slice();
            match super::pragma::get_int32(s.strip_prefix(b"-").unwrap_or(s)) {
                Some(n) if p.numeric => mx = if n <= 0 { 100 } else { i64::from(n) },
                _ => return Ok(rows),
            }
        }
        if self.deferred.is_some() || self.conn.alias.is_some() || self.conn.is_temp {
            return Ok(rows);
        }
        let mut out = AVec::new();
        ic_keep(&mut out, rows);
        let mut sql = copy_vec(if quick {
            &b"PRAGMA quick_check("[..]
        } else {
            b"PRAGMA integrity_check("
        });
        let n = sql.len();
        let explicit = self.conn.explicit_txn;
        // 0: the temp database, then each attached one.
        for d in 0..=self.conn.attached.len() {
            let left = mx
                - out
                    .iter()
                    .filter_map(|r| r.as_slice().first())
                    .map(ic_spent)
                    .sum::<i64>();
            if left <= 0 {
                break;
            }
            sql.truncate(n);
            match only {
                Some((o, _)) if o != d => continue,
                Some((_, Some(a))) => {
                    let a = match a {
                        a if d == 0 && super::temp::is_temp_schema_name(a) => &b"sqlite_master"[..],
                        a => a,
                    };
                    sql.push(b'\'');
                    for &c in a {
                        sql.push(c);
                        if c == b'\'' {
                            sql.push(c);
                        }
                    }
                    sql.push(b'\'');
                }
                _ => super::pragma::dec(left, &mut sql),
            }
            sql.push(b')');
            let text = core::str::from_utf8(sql.as_slice()).unwrap_or_default();
            let (ran, r) = match d.checked_sub(1) {
                None => match self.conn.temp.as_deref_mut() {
                    Some(c) => {
                        let (ran, r) = run_kept(c, text).await;
                        (ran, r.map_err(super::temp::mem_err))
                    }
                    None => continue,
                },
                Some(i) => match self.conn.attached.as_mut_slice().get_mut(i) {
                    Some(a) => {
                        if explicit {
                            a.used.set(true);
                        }
                        let f: Boxed<'_, (Ran, Result<(), S::Error>)> =
                            Box::pin(run_kept(&mut a.conn, text));
                        f.await
                    }
                    None => continue,
                },
            };
            ic_keep(&mut out, ran.rows);
            if let Err(e) = r {
                self.deferred = Some(e);
                break;
            }
        }
        if out.is_empty() && self.deferred.is_none() {
            let mut r = AVec::new();
            r.push(OwnedValue::Text(copy_vec(b"ok")));
            out.push(r);
        }
        Ok(out)
    }

    /// The rows of `pragma_integrity_check` / `pragma_quick_check`
    /// (v0.17, with `vtab`) for the filter's arguments `argv` (the
    /// pin's `pragmaVtabFilter`: `arg`, then `schema`, as text), with
    /// the error the check met after them: `PRAGMA "schema".
    /// integrity_check('arg')`. The argument is always a table name
    /// (quoted, so `2` is "no such table: 2"), found in `schema` or —
    /// without one — in temp, main, then each attached database
    /// ("no such table" otherwise; an unknown `schema` is "unknown
    /// database"); with neither, every database is checked under one
    /// error limit. Each row is the result, then `arg` and `schema`;
    /// the error that waits after them comes with them.
    #[cfg(feature = "vtab")]
    pub(super) async fn integrity_tvf(
        &mut self,
        argv: &[OwnedValue],
        quick: bool,
    ) -> Result<(Rows, Option<Error<S::Error>>), S::Error> {
        let txt = |i: usize| match argv.get(i) {
            None | Some(OwnedValue::Null) => None,
            Some(v) => Some(value_text(v)),
        };
        let (arg, schema) = (txt(0), txt(1));
        // Main's (`vtab_rows_of`) checks every database.
        if self.conn.alias.is_some() || self.conn.is_temp {
            return Err(Error::Unsupported);
        }
        let mut db = match &schema {
            None => {
                // Unqualified, the pin's lookup opens the temp
                // database (v0.17 review fix: a main table's check
                // left it closed).
                let open: Boxed<'_, Result<_, S::Error>> = Box::pin(self.conn.temp_conn());
                open.await?;
                None
            }
            Some(s) => match self.conn.locate(Some(s.as_slice()), b"", false) {
                Ok(l) => Some(l),
                Err(()) => {
                    return Err(says!(
                        self.conn.env.notes,
                        UnknownDatabase,
                        "unknown database {}",
                        Nm(super::pragma::literal(s.as_slice()).as_slice())
                    ));
                }
            },
        };
        let conn = &*self.conn;
        // A view's check reads nothing: `ok`.
        let mut view = false;
        if let Some(a) = &arg {
            let a = a.as_slice();
            // The pin's sqlite3FindTable (v0.17 review fix): a table or
            // view of the catalog, `sqlite_master` / `sqlite_schema` in
            // every database, the temp schema's other names only there.
            let has = |l: Loc| {
                if super::temp::is_temp_schema_name(a) {
                    l == Loc::Temp
                } else if l == Loc::Main {
                    crate::schema::Catalog::is_schema_name(a)
                        || conn.catalog.taken(&conn.catalog_arena, a) == Some(false)
                } else {
                    crate::schema::Catalog::is_schema_name(a) || conn.holds(l, a, false)
                }
            };
            let l = match db {
                None => [Loc::Temp, Loc::Main]
                    .into_iter()
                    .chain((0..conn.attached.len()).map(Loc::Att))
                    .find(|&l| has(l))
                    .unwrap_or(Loc::Nowhere),
                Some(l) if has(l) => l,
                Some(_) => Loc::Nowhere,
            };
            if l == Loc::Nowhere {
                return Err(says!(
                    conn.env.notes,
                    UnknownTable,
                    "no such table: {}",
                    Qn(schema.as_ref().map(AVec::as_slice), a)
                ));
            }
            view = l != Loc::Main && conn.is_view_in(l, a);
            db = Some(l);
        }
        let plan = super::pragma::PragmaPlan {
            prag: Some(if quick {
                super::pragma::Prag::QuickCheck
            } else {
                super::pragma::Prag::IntegrityCheck
            }),
            arg: arg.clone(),
            numeric: false,
            // (A `schema` argument: the temp database stays closed.)
            main_only: schema.is_some(),
        };
        // (The error after the rows waits in `deferred`; an earlier
        // cursor's comes first.)
        let saved = self.deferred.take();
        let rows = if matches!(db, None | Some(Loc::Main)) {
            self.integrity(&plan, quick).await
        } else {
            Ok(AVec::new())
        };
        let only = match db {
            Some(Loc::Temp) => Some(0),
            Some(Loc::Att(i)) => Some(i + 1),
            _ => None,
        };
        let rows = match rows {
            Ok(_) if view => {
                let (mut r, mut v) = (AVec::new(), AVec::new());
                v.push(OwnedValue::Text(copy_vec(b"ok")));
                r.push(v);
                Ok(r)
            }
            Ok(r) if db != Some(Loc::Main) => {
                let a = arg.as_ref().map(|a| a.as_slice());
                self.integrity_rest(&plan, quick, r, only.map(|o| (o, a)))
                    .await
            }
            r => r,
        };
        let err = self.deferred.take();
        let rows = match rows {
            Ok(r) => r,
            Err(e) => {
                self.deferred = saved;
                return Err(e);
            }
        };
        if rows.is_empty()
            && let Some(e) = err
        {
            self.deferred = saved;
            return Err(e);
        }
        self.deferred = saved;
        let mut out = AVec::new();
        for (k, r) in rows.into_iter().enumerate() {
            let mut v = r;
            v.truncate(1);
            for x in [&arg, &schema] {
                v.push(x.clone().map_or(OwnedValue::Null, OwnedValue::Text));
            }
            out.push((v, i64::try_from(k + 1).ok()));
        }
        Ok((out, err))
    }

    /// The rows of external source `sp.ext` (`ext_source`), read from
    /// its database now (on an attached or TEMP database, from what
    /// main lent it: `session::far`).
    pub(super) async fn scan_ext(&mut self, sp: &super::SourcePlan) -> Result<Rows, S::Error> {
        let k = usize::from(sp.ext).saturating_sub(1);
        let (db, name) = {
            let ext = self.conn.ext.borrow();
            let Some(e) = ext.as_slice().get(k) else {
                return Err(Error::Schema {
                    kind: SchemaKind::UnknownTable,
                });
            };
            if let Some(r) = &e.rows {
                return Ok(r.clone());
            }
            (e.db, e.name.clone())
        };
        // Read once per execution (v0.16 review fix: a correlated
        // subquery read the whole table again for every outer row):
        // only a TEMP trigger's program changes another database
        // meanwhile (`trigger::xdb`), and the rows are forgotten
        // then.
        let conn = &mut *self.conn;
        let routed = conn.alias.is_some() || conn.is_temp;
        #[cfg(feature = "attach_index")]
        let lent = conn.lent(db).is_some_and(|c| {
            // (Not a virtual table, which main reads.)
            let ca = &c.catalog_arena;
            c.catalog.find_readable(ca, name.as_slice()).is_some()
        });
        #[cfg(not(feature = "attach_index"))]
        let lent = false;
        let rows = if !routed || lent {
            conn.ext_rows(db, name.as_slice()).await?
        } else {
            #[cfg(feature = "temp_triggers")]
            if conn.host.is_some() || conn.rot.is_some() {
                conn.read_ext(db, name).await?
            } else {
                return Err(Error::Schema {
                    kind: SchemaKind::UnknownTable,
                });
            }
            #[cfg(not(feature = "temp_triggers"))]
            return Err(Error::Schema {
                kind: SchemaKind::UnknownTable,
            });
        };
        if let Some(e) = self.conn.ext.borrow_mut().as_mut_slice().get_mut(k) {
            e.rows = Some(rows.clone());
        }
        Ok(rows)
    }

    /// Forget the rows `scan_ext` kept (a new execution, after
    /// `reset`, reads them again).
    #[cfg(feature = "params")]
    pub(super) fn forget_ext_rows(&mut self) {
        if self.conn.alias.is_none() && !self.conn.is_temp {
            for e in self.conn.ext.borrow_mut().as_mut_slice().iter_mut() {
                e.rows = None;
            }
        }
    }
}

#[cfg(feature = "expr_index")]
impl<S: Storage> Connection<S> {
    /// The connection whose catalog holds source `sp`'s table (`Own`):
    /// this one for a table of its own; for a table of another
    /// database, that database's (or, on an attached or the TEMP
    /// database, what main lent it: `session::far`), when its B-tree
    /// can be read in place (a rowid table: `sp.root` is set,
    /// `plan_ext_source` / `plan_temp_source`). `None` otherwise (the
    /// source's rows are read whole, `scan_temp`).
    pub(super) fn owner(&self, sp: &super::SourcePlan) -> Option<super::xindex::Own<'_, S>> {
        if !sp.temp {
            return Some(super::xindex::Own::Db(self));
        }
        if sp.root <= 1 {
            return None;
        }
        #[cfg(not(feature = "attach_index"))]
        if self.is_temp || self.alias.is_some() {
            return None;
        }
        match self.src_db(sp) {
            #[cfg(feature = "attach_index")]
            d if d >= FAR => self.reach(d & !FAR),
            1 => self.temp.as_deref().map(super::xindex::Own::Temp),
            d => self
                .attached
                .as_slice()
                .get(usize::from(d).checked_sub(2)?)
                .map(|a| super::xindex::Own::Db(&*a.conn)),
        }
    }

    /// Source `sp`'s database in main's numbering (0 this one, 1 the
    /// TEMP database, 2 + i attached database i); on an attached or
    /// the TEMP database, 0 or `FAR` | the number of a lent one.
    pub(super) fn src_db(&self, sp: &super::SourcePlan) -> u8 {
        if !sp.temp {
            return 0;
        }
        #[cfg(feature = "attach_index")]
        let far = if self.alias.is_some() || self.is_temp {
            FAR
        } else {
            0
        };
        #[cfg(not(feature = "attach_index"))]
        let far = 0;
        match usize::from(sp.ext).checked_sub(1) {
            None => 1,
            Some(k) => self
                .ext
                .borrow()
                .as_slice()
                .get(k)
                .map_or(0, |e| e.db | far),
        }
    }

    /// Whether database `db` (`src_db`) still has the table rooted at
    /// `root` with `ncols` columns (and index `index`, unless 0) a
    /// planned access path reads: an error when a DDL statement of
    /// that database replaced them since the statement was planned (as
    /// `scan_temp` checks), so no freed page is read.
    pub(super) fn check_src(
        &self,
        db: u8,
        root: u32,
        ncols: usize,
        index: u32,
    ) -> Result<(), S::Error> {
        let ok = |cat: &crate::schema::Catalog| {
            cat.tables
                .iter()
                .any(|t| t.root == root && t.columns.len() == ncols)
                && (index == 0 || cat.indexes.iter().any(|i| i.root == index))
        };
        let here = match db {
            0 => true,
            1 => self.temp.as_deref().is_some_and(|c| ok(&c.catalog)),
            #[cfg(feature = "attach_index")]
            d if d >= FAR => match self.reach(d & !FAR) {
                Some(super::xindex::Own::Db(c)) => ok(&c.catalog),
                Some(super::xindex::Own::Temp(c)) => ok(&c.catalog),
                None => false,
            },
            d => self
                .attached
                .as_slice()
                .get(usize::from(d).saturating_sub(2))
                .is_some_and(|a| ok(&a.conn.catalog)),
        };
        if here {
            Ok(())
        } else {
            Err(Error::Schema {
                kind: SchemaKind::UnknownTable,
            })
        }
    }

    /// The pager of database `db` (`src_db`; `check_src` first).
    /// Reading an attached database inside a transaction locks it
    /// against DETACH.
    pub(super) fn pager_of(&mut self, db: u8) -> Result<super::xindex::Pg<'_, S>, S::Error> {
        use super::xindex::Pg;
        let txn = self.explicit_txn;
        match db {
            0 => Ok(Pg::Db(&mut self.pager)),
            1 => match self.temp.as_deref_mut() {
                Some(c) => Ok(Pg::Temp(&mut c.pager)),
                None => Err(Error::Unsupported),
            },
            #[cfg(feature = "attach_index")]
            d if d >= FAR => self.reach_pager(d & !FAR).ok_or(Error::Unsupported),
            d => match self
                .attached
                .as_mut_slice()
                .get_mut(usize::from(d).saturating_sub(2))
            {
                Some(a) => {
                    if txn {
                        a.used.set(true);
                    }
                    Ok(Pg::Db(&mut a.conn.pager))
                }
                None => Err(Error::Unsupported),
            },
        }
    }
}
