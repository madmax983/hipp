//! Result column names and declared types (v0.17, `sql`): the pin's
//! `sqlite3_column_name` and `sqlite3_column_decltype`, behind
//! [`Statement::column_name`] and [`Statement::column_decltype`].
//!
//! The names are worked out from the statement's text, parsed again,
//! and the catalog, the way the pin's `generateColumnNames` does under
//! its default `short_column_names`:
//!
//! - an `AS` alias names its column;
//! - an unaliased column reference is named by its source's column: a
//!   table's declared name (`SELECT ab FROM t(Ab)` is `Ab`), a FROM
//!   subquery's, view's or CTE's own column name (made unique with
//!   `:1`, `:2`, ... as the pin's `sqlite3ColumnsFromExprList` makes
//!   them), `rowid` or the INTEGER PRIMARY KEY's name for a rowid;
//! - `*` and `t.*` expand to their sources' column names (a USING or
//!   NATURAL join's shared columns once, a virtual table's HIDDEN
//!   columns never);
//! - anything else, a double-quoted string included, is named by its
//!   text as written;
//! - a compound is named by its first core, VALUES by `column1`, ...;
//! - a PRAGMA by its columns (`cid`, `name`, ...) or its own name;
//! - RETURNING by the same rules over the target table.
//!
//! A column's declared type is the pin's `columnType`: a column
//! reference's declared type as `PRAGMA table_info` shows it (none for
//! a column declared without one), followed through FROM subqueries,
//! views and CTEs (a compound's rightmost core, as on the pin), a
//! rowid's `INTEGER`, a scalar subquery's first column's; no type for
//! any other expression, COLLATE included.
//!
//! The work is done on the first call that asks, once per statement;
//! a statement that never asks pays nothing.

use super::*;
#[cfg(feature = "nested_from")]
use crate::nested::{Nest, NestKind};
use crate::sql::ast::{Expr, FromSource, SelectItem, SelectStmt};

/// One statement's result column names and declared types.
pub(super) struct ColMeta {
    pub(super) names: AVec<AVec<u8>>,
    pub(super) decls: AVec<Option<AVec<u8>>>,
}

/// One result or source column: its name, its declared type, and
/// whether `*` leaves it out (a virtual table's HIDDEN column).
#[derive(Clone)]
struct Col {
    name: AVec<u8>,
    decl: Option<AVec<u8>>,
    hidden: bool,
    /// What a parenthesised join's column stands for (v0.17).
    #[cfg(feature = "nested_from")]
    nest: Option<crate::nested::Nest>,
}

fn col(name: &[u8], decl: Option<AVec<u8>>) -> Col {
    Col {
        name: copy_vec(name),
        decl,
        hidden: false,
        #[cfg(feature = "nested_from")]
        nest: None,
    }
}

impl Col {
    /// Whether `*` (`table` None) or `table.*` shows the column.
    fn shown(&self, _table: Option<&[u8]>) -> bool {
        #[cfg(feature = "nested_from")]
        if let Some(n) = &self.nest {
            return n.shown(_table);
        }
        !self.hidden
    }

    /// The column as a result column: what it stands for inside a
    /// parenthesised join is that join's alone.
    fn plain(&self) -> Col {
        col(self.name.as_slice(), self.decl.clone())
    }
}

/// `columnN` (1-based).
fn numbered(i: usize) -> AVec<u8> {
    let mut n = copy_vec(b"column");
    let mut digits = AVec::new();
    let mut k = i;
    loop {
        digits.push(b'0' + (k % 10) as u8);
        k /= 10;
        if k == 0 {
            break;
        }
    }
    while let Some(d) = digits.pop() {
        n.push(d);
    }
    n
}

/// One FROM source as name resolution sees it.
struct Src {
    /// The alias, else the table's name as written.
    key: AVec<u8>,
    cols: AVec<Col>,
    /// A rowid reference's name and type: the INTEGER PRIMARY KEY
    /// column, else `rowid` / `INTEGER`; `None` for a source with no
    /// rowid to name (a subquery, view or CTE).
    rowid: Option<Col>,
    using: AVec<AVec<u8>>,
    natural: bool,
    /// The table's own name (a subquery's alias): `PRAGMA
    /// full_column_names` writes it before the column's.
    #[cfg(feature = "pragma_settings")]
    real: AVec<u8>,
    /// What `*` writes before a column's name then: the alias, else
    /// `real`.
    #[cfg(feature = "pragma_settings")]
    star: AVec<u8>,
}

/// The pin's name for a FROM subquery without an alias. (Its number is
/// kept with `explain`; a build without that leaf prints 0.)
#[cfg(feature = "pragma_settings")]
fn unnamed(d: &SelectStmt) -> AVec<u8> {
    let mut out = copy_vec(b"(subquery-");
    #[cfg(feature = "explain")]
    pragma::dec(i64::from(d.sel), &mut out);
    #[cfg(not(feature = "explain"))]
    {
        let _ = d;
        out.push(b'0');
    }
    out.push(b')');
    out
}

/// `table.column`.
#[cfg(feature = "pragma_settings")]
fn dotted(table: &[u8], name: &[u8]) -> AVec<u8> {
    let mut out = copy_vec(table);
    out.push(b'.');
    out.extend_from_slice(name);
    out
}

/// The name of FROM source `f`'s table as the schema spells it.
#[cfg(feature = "pragma_settings")]
fn real_name<T: Storage>(c: &Connection<T>, name: &[u8]) -> Option<AVec<u8>> {
    // (The schema table goes by its first name there.)
    if crate::schema::Catalog::is_schema_name(name) && !c.is_temp {
        return Some(copy_vec(b"sqlite_master"));
    }
    if c.is_temp && (eq_ci(name, b"sqlite_temp_schema") || eq_ci(name, b"sqlite_temp_master")) {
        return Some(copy_vec(b"sqlite_temp_master"));
    }
    let ca = &c.catalog_arena;
    c.catalog
        .objects
        .iter()
        .map(|h| handle_bytes(ca, *h))
        .find(|n| eq_ci(n, name))
        .map(copy_vec)
}

/// What one database knows of a table or view name.
struct Found {
    cols: AVec<Col>,
    rowid: Option<Col>,
}

/// A common table expression in scope: its name, its column list as
/// written, its body.
type Cte<'a> = (AVec<u8>, AVec<AVec<u8>>, &'a SelectStmt);

/// The deepest view / subquery nesting followed for names (a deeper
/// statement fails to plan on the pin long before).
const MAX_DEPTH: usize = 64;

fn is_rowid(n: &[u8]) -> bool {
    eq_ci(n, b"rowid") || eq_ci(n, b"_rowid_") || eq_ci(n, b"oid")
}

/// Make names unique as the pin's `sqlite3ColumnsFromExprList` does:
/// a repeat (ignoring case) gets `:1`, `:2`, ... after its name (a
/// `:N` suffix it already has replaced), and none is TRUE or FALSE
/// (`columnN` instead).
fn make_unique(cols: &mut [Col]) {
    let mut seen: AVec<AVec<u8>> = AVec::new();
    for (i, c) in cols.iter_mut().enumerate() {
        if eq_ci(c.name.as_slice(), b"true") || eq_ci(c.name.as_slice(), b"false") {
            c.name = copy_vec(b"column");
            crate::record::render_int(i as i64 + 1, &mut c.name);
        }
        let mut cnt = 0i64;
        while seen.iter().any(|s| eq_ci(s.as_slice(), c.name.as_slice())) {
            cnt += 1;
            let mut v = copy_vec(crate::rules::name_stem(c.name.as_slice()));
            v.push(b':');
            crate::record::render_int(cnt, &mut v);
            c.name = v;
        }
        seen.push(c.name.clone());
    }
}

/// A table-valued function's columns that are not a virtual table
/// of the catalog: `json_each` / `json_tree` (the last two HIDDEN)
/// and `pragma_*`. `None`: look the name up as a table.
fn tvf_cols(name: &[u8]) -> Option<AVec<Col>> {
    let mut out = AVec::new();
    #[cfg(feature = "json")]
    if crate::json::tvf_kind(name) != 0 {
        for (i, n) in crate::json::TVF_COLUMNS.iter().enumerate() {
            let mut c = col(n, None);
            c.hidden = i >= crate::json::TVF_VISIBLE;
            out.push(c);
        }
        return Some(out);
    }
    let p = name.get(..7).filter(|p| eq_ci(p, b"pragma_"))?;
    let rest = &name[p.len()..];
    for n in pragma::column_names(rest).iter() {
        out.push(col(n.as_slice(), None));
    }
    Some(out)
}

/// Name `table`'s (or view's) columns in database `c`, `None` when it
/// has no such object. `view` names a view from its text (`Namer::view`).
fn lookup<T: Storage>(c: &Connection<T>, name: &[u8]) -> Option<Found> {
    let arena =
        Arena::new(Scope::Statement, c.cfg.stmt_init, c.cfg.stmt_max).with_functions(&c.env.notes);
    let rows = c.table_info_rows(&arena, name, true).ok()?;
    if rows.is_empty() {
        return None;
    }
    let mut cols = AVec::new();
    let mut pks: AVec<usize> = AVec::new();
    let is_vtab = {
        #[cfg(feature = "vtab")]
        {
            c.catalog.find_vtab(&c.catalog_arena, name).is_some()
                || c.catalog.find(&c.catalog_arena, name).is_none()
                    && !crate::schema::Catalog::is_schema_name(name)
                    && !eq_ci(name, b"sqlite_temp_schema")
                    && !eq_ci(name, b"sqlite_temp_master")
        }
        #[cfg(not(feature = "vtab"))]
        false
    };
    for r in rows.iter() {
        let r = r.as_slice();
        let text = |k: usize| match r.get(k) {
            Some(OwnedValue::Text(t)) => t.as_slice(),
            _ => &[],
        };
        let int = |k: usize| match r.get(k) {
            Some(OwnedValue::Integer(v)) => *v,
            _ => 0,
        };
        let hidden = int(6);
        let ty = text(2);
        // A column declared without a type has none; a virtual
        // table's HIDDEN column has the empty one (the pin strips
        // `HIDDEN` from its type).
        let decl = if ty.is_empty() && !(is_vtab && hidden == 1) {
            None
        } else {
            Some(copy_vec(ty))
        };
        if int(5) > 0 {
            pks.push(cols.len());
        }
        cols.push(Col {
            name: copy_vec(text(1)),
            decl,
            hidden: is_vtab && hidden == 1,
            #[cfg(feature = "nested_from")]
            nest: None,
        });
    }
    let rowid = match pks.as_slice() {
        [k] if cols[*k]
            .decl
            .as_ref()
            .is_some_and(|d| eq_ci(d.as_slice(), b"INTEGER")) =>
        {
            Some(cols[*k].clone())
        }
        _ => Some(col(b"rowid", Some(copy_vec(b"INTEGER")))),
    };
    Some(Found { cols, rowid })
}

/// A list of column names.
type Names = AVec<AVec<u8>>;

/// A view of database `c` named `name`: its stored text and the
/// planner's names for it (`None`: it cannot be planned there).
fn view_of<T: Storage>(c: &Connection<T>, name: &[u8]) -> Option<(AVec<u8>, Option<Names>)> {
    let v = c.catalog.find_view(&c.catalog_arena, name)?;
    let sql = copy_vec(handle_bytes(&c.catalog_arena, v.sql));
    Some((sql, c.view_columns(name)))
}

struct Namer<'a, S: Storage> {
    conn: &'a Connection<S>,
    arena: &'a Arena,
    /// The common table expressions in scope, innermost last.
    ctes: AVec<Cte<'a>>,
    depth: usize,
}

impl<'a, S: Storage> Namer<'a, S> {
    fn bytes(&self, h: crate::arena::ABytes) -> AVec<u8> {
        copy_vec(handle_bytes(self.arena, h))
    }

    fn push_ctes(&mut self, w: &'a crate::sql::With) {
        for c in w.ctes.iter() {
            let cols = c.columns.iter().map(|h| self.bytes(*h)).collect();
            self.ctes.push((self.bytes(c.name), cols, &c.select));
        }
    }

    fn top(&mut self, ast: &'a Ast) -> AVec<Col> {
        match ast {
            Ast::Select(sel) => self.select(sel, false),
            Ast::With { with, body } => {
                let mark = self.ctes.len();
                self.push_ctes(with);
                let out = self.top(body);
                self.ctes.truncate(mark);
                out
            }
            Ast::Insert {
                table, returning, ..
            } => self.write(*table, None, returning.as_slice(), "rows inserted"),
            Ast::Update {
                table,
                alias,
                returning,
                ..
            } => self.write(*table, *alias, returning.as_slice(), "rows updated"),
            Ast::Delete {
                table, returning, ..
            } => self.write(*table, None, returning.as_slice(), "rows deleted"),
            Ast::Pragma { name, .. } => pragma::column_names(handle_bytes(self.arena, *name))
                .iter()
                .map(|n| col(n.as_slice(), None))
                .collect(),
            _ => AVec::new(),
        }
    }

    /// `real_name` in the first database that has it, TEMP first.
    #[cfg(feature = "pragma_settings")]
    fn real(&self, name: &[u8]) -> AVec<u8> {
        let conn = self.conn;
        conn.temp
            .as_deref()
            .and_then(|t| real_name(t, name))
            .or_else(|| real_name(conn, name))
            .or_else(|| conn.attached.iter().find_map(|a| real_name(&*a.conn, name)))
            .unwrap_or_else(|| copy_vec(name))
    }

    /// The naming flags `(full, short)`; the pin's defaults inside a
    /// subquery or view.
    #[cfg(feature = "pragma_settings")]
    fn naming(&self) -> (bool, bool) {
        use super::settings::Flag;
        (
            self.conn.setting(Flag::FullColumnNames),
            self.conn.setting(Flag::ShortColumnNames),
        )
    }

    /// The columns of an INSERT / UPDATE / DELETE: its RETURNING
    /// clause's, else the count `PRAGMA count_changes` returns.
    fn write(
        &mut self,
        table: crate::arena::ABytes,
        alias: Option<crate::arena::ABytes>,
        items: &'a [SelectItem],
        label: &str,
    ) -> AVec<Col> {
        #[cfg(feature = "pragma_settings")]
        if items.is_empty() {
            return core::iter::once(col(label.as_bytes(), None)).collect();
        }
        let _ = label;
        self.returning(table, alias, items)
    }

    /// A RETURNING clause's columns, over the target table.
    fn returning(
        &mut self,
        table: crate::arena::ABytes,
        alias: Option<crate::arena::ABytes>,
        items: &'a [SelectItem],
    ) -> AVec<Col> {
        let tname = self.bytes(table);
        let found = self.table(None, tname.as_slice());
        let key = alias.map_or_else(|| tname.clone(), |a| self.bytes(a));
        let mut srcs = AVec::new();
        srcs.push(Src {
            key,
            cols: found.as_ref().map(|f| f.cols.clone()).unwrap_or_default(),
            rowid: found.and_then(|f| f.rowid),
            using: AVec::new(),
            natural: false,
            #[cfg(feature = "pragma_settings")]
            real: self.real(tname.as_slice()),
            #[cfg(feature = "pragma_settings")]
            star: self.real(tname.as_slice()),
        });
        self.items(items, srcs.as_slice(), false)
    }

    /// A SELECT's columns: its first core's names. `sub`: as a FROM
    /// subquery, CTE or view body names its columns (made unique),
    /// whose types are its rightmost core's.
    fn select(&mut self, sel: &'a SelectStmt, sub: bool) -> AVec<Col> {
        if self.depth >= MAX_DEPTH {
            return AVec::new();
        }
        self.depth += 1;
        let mark = self.ctes.len();
        if let Some(w) = &sel.with {
            self.push_ctes(w);
        }
        let mut out = self.core(sel, sub);
        if sub && let Some((_, last)) = sel.compound.as_slice().last() {
            let types = self.core(last, sub);
            for (i, c) in out.as_mut_slice().iter_mut().enumerate() {
                c.decl = types.as_slice().get(i).and_then(|t| t.decl.clone());
            }
        }
        self.ctes.truncate(mark);
        if sub {
            make_unique(out.as_mut_slice());
        }
        self.depth -= 1;
        out
    }

    /// One core's columns (VALUES: `column1`, ..., no types).
    fn core(&mut self, sel: &'a SelectStmt, sub: bool) -> AVec<Col> {
        if let Some(first) = sel.values.as_slice().first() {
            return (1..=first.len())
                .map(|i| Col {
                    name: numbered(i),
                    decl: None,
                    hidden: false,
                    #[cfg(feature = "nested_from")]
                    nest: None,
                })
                .collect();
        }
        let srcs = self.sources(sel.from.as_slice());
        self.items(sel.items.as_slice(), srcs.as_slice(), sub)
    }

    fn items(&mut self, items: &'a [SelectItem], srcs: &[Src], sub: bool) -> AVec<Col> {
        let mut out = AVec::new();
        for it in items {
            match it {
                #[cfg(feature = "nested_from")]
                SelectItem::Nested => out = nested(srcs),
                SelectItem::Star(_) => {
                    for (k, s) in srcs.iter().enumerate() {
                        for c in s.cols.iter().filter(|c| c.shown(None)) {
                            if !joined(srcs, k, c.name.as_slice()) {
                                out.push(self.star(s, c, sub));
                            }
                        }
                    }
                }
                SelectItem::TableStar(t) => {
                    let t = handle_bytes(self.arena, *t);
                    // (Every source of the name: `a.*` over `a, a`
                    // with USING shows both.)
                    for s in srcs.iter().filter(|s| eq_ci(s.key.as_slice(), t)) {
                        for c in s.cols.iter().filter(|c| !c.hidden) {
                            out.push(self.star(s, c, sub));
                        }
                    }
                    #[cfg(feature = "nested_from")]
                    for c in srcs.iter().flat_map(|s| s.cols.iter()) {
                        if c.nest.is_some() && c.shown(Some(t)) {
                            out.push(c.plain());
                        }
                    }
                }
                SelectItem::Expr(e, alias, text) => {
                    let decl = self.decl(e, srcs);
                    let name = match alias {
                        Some(a) => self.bytes(*a),
                        None => self.expr_name(e, srcs, sub, *text),
                    };
                    out.push(Col {
                        name,
                        decl,
                        hidden: false,
                        #[cfg(feature = "nested_from")]
                        nest: None,
                    });
                }
            }
        }
        out
    }

    /// Column `c` of source `s` as `*` names it: with its table when
    /// `full_column_names` is on and `short_column_names` off.
    fn star(&self, s: &Src, c: &Col, sub: bool) -> Col {
        #[cfg(feature = "pragma_settings")]
        if !sub && self.naming() == (true, false) {
            let mut c = c.plain();
            c.name = dotted(s.star.as_slice(), c.name.as_slice());
            return c;
        }
        let _ = (s, sub);
        c.plain()
    }

    /// An unaliased result expression's name. At the top a column
    /// reference is named by its source's column (a double-quoted
    /// string that names none by its text); in a subquery by its
    /// name as written (COLLATE skipped).
    fn expr_name(&self, e: &Expr, srcs: &[Src], sub: bool, text: crate::arena::ABytes) -> AVec<u8> {
        let mut e = e;
        if sub {
            while let Expr::Collate(inner, ..) = e {
                e = inner;
            }
        }
        if let Expr::Column { table, name, .. } = e {
            let n = handle_bytes(self.arena, *name);
            if sub {
                return copy_vec(n);
            }
            let t = table.map(|t| handle_bytes(self.arena, t));
            #[cfg(feature = "pragma_settings")]
            match self.naming() {
                (false, false) => return self.bytes(text),
                (true, _) => {
                    for s in srcs {
                        if t.is_none_or(|t| eq_ci(s.key.as_slice(), t))
                            && let Some(c) = resolve(core::slice::from_ref(s), None, n)
                        {
                            return dotted(s.real.as_slice(), c.name.as_slice());
                        }
                    }
                }
                _ => {}
            }
            if let Some(c) = resolve(srcs, t, n) {
                return c.name;
            }
        }
        self.bytes(text)
    }

    /// An expression's declared type (the pin's `columnType`).
    fn decl(&mut self, e: &'a Expr, srcs: &[Src]) -> Option<AVec<u8>> {
        match e {
            Expr::Column { table, name, .. } => {
                let t = table.map(|t| handle_bytes(self.arena, t));
                resolve(srcs, t, handle_bytes(self.arena, *name))?.decl
            }
            Expr::ScalarSubquery(s) => {
                let cols = self.select(s, true);
                cols.as_slice().first()?.decl.clone()
            }
            _ => None,
        }
    }

    fn sources(&mut self, from: &'a [FromSource]) -> AVec<Src> {
        let mut out = AVec::new();
        for f in from {
            let name = self.bytes(f.table);
            let key = f.alias.map_or_else(|| name.clone(), |a| self.bytes(a));
            let using = f.using.iter().map(|u| self.bytes(*u)).collect();
            let (cols, rowid) = if let Some(d) = &f.derived {
                (self.select(d, true), None)
            } else {
                let tvf = if f.args.is_some() {
                    tvf_cols(name.as_slice())
                } else {
                    None
                };
                let cte = if f.qualified || tvf.is_some() {
                    None
                } else {
                    self.ctes
                        .iter()
                        .rposition(|(n, _, _)| eq_ci(n.as_slice(), name.as_slice()))
                };
                match (tvf, cte) {
                    (Some(cols), _) => (cols, None),
                    (None, Some(i)) => {
                        let (names, body) = (self.ctes[i].1.clone(), self.ctes[i].2);
                        // The CTE's body sees the CTEs before it.
                        let saved: AVec<Cte<'a>> =
                            self.ctes.as_slice()[i..].iter().cloned().collect();
                        self.ctes.truncate(i);
                        let mut cols = self.select(body, true);
                        self.ctes.extend_from_slice(saved.as_slice());
                        if !names.is_empty() {
                            cols = rename(cols, names.as_slice());
                            make_unique(cols.as_mut_slice());
                        }
                        (cols, None)
                    }
                    (None, None) => {
                        let schema = schema_of(f, self.arena);
                        match self.table(schema.as_ref().map(|s| s.as_slice()), name.as_slice()) {
                            Some(found) => (found.cols, found.rowid),
                            None => (AVec::new(), None),
                        }
                    }
                }
            };
            out.push(Src {
                #[cfg(feature = "pragma_settings")]
                star: match (&f.derived, f.alias) {
                    (_, Some(_)) => key.clone(),
                    (Some(d), None) => unnamed(d),
                    (None, None) => self.real(name.as_slice()),
                },
                #[cfg(feature = "pragma_settings")]
                real: match (&f.derived, f.alias) {
                    (Some(_), Some(_)) => key.clone(),
                    (Some(d), None) => unnamed(d),
                    (None, _) => self.real(name.as_slice()),
                },
                key,
                cols,
                rowid,
                using,
                natural: f.natural,
            });
        }
        out
    }

    /// A table's or view's columns, TEMP first, then main, then the
    /// attached databases, as the pin resolves an unqualified name.
    fn table(&mut self, schema: Option<&[u8]>, name: &[u8]) -> Option<Found> {
        let want = |db: &[u8]| schema.is_none_or(|s| eq_ci(s, db));
        let conn = self.conn;
        if want(b"temp")
            && let Some(t) = conn.temp.as_deref()
            && let Some(f) = self.object(t, name)
        {
            return Some(f);
        }
        if want(b"main")
            && let Some(f) = self.object(conn, name)
        {
            return Some(f);
        }
        #[cfg(feature = "attach")]
        for a in conn.attached.iter() {
            if want(a.name.as_slice())
                && let Some(f) = self.object(&*a.conn, name)
            {
                return Some(f);
            }
        }
        None
    }

    /// `table`'s lookup in one database: a view from its text (the
    /// planner's names, its text's types), else a table's columns.
    fn object<T: Storage>(&mut self, c: &Connection<T>, name: &[u8]) -> Option<Found> {
        let Some((sql, planned)) = view_of(c, name) else {
            return lookup(c, name);
        };
        let parsed = self.view(sql.as_slice());
        let mut cols = match planned {
            Some(names) => match parsed {
                Some(p) if p.len() == names.len() => rename(p, names.as_slice()),
                _ => names.iter().map(|n| col(n.as_slice(), None)).collect(),
            },
            // A TEMP view the temp database cannot plan (it reads
            // main's objects) is named from its text, as the pin
            // names it.
            None => parsed?,
        };
        make_unique(cols.as_mut_slice());
        Some(Found { cols, rowid: None })
    }

    /// A view's columns from its stored text: its column list, else
    /// its SELECT's names; the SELECT's types.
    fn view(&mut self, sql: &[u8]) -> Option<AVec<Col>> {
        if self.depth >= MAX_DEPTH {
            return None;
        }
        let cfg = &self.conn.cfg;
        let arena = Arena::new(Scope::Statement, cfg.stmt_init, cfg.stmt_max)
            .with_functions(&self.conn.env.notes);
        let ast = crate::sql::parse::<()>(sql, &arena, self.conn.lim()).ok()?;
        let Ast::CreateView {
            columns, select, ..
        } = &ast
        else {
            return None;
        };
        let mut nm = Namer {
            conn: self.conn,
            arena: &arena,
            ctes: AVec::new(),
            depth: self.depth + 1,
        };
        let cols = nm.select(select, true);
        Some(match columns {
            Some(c) => {
                let names: AVec<AVec<u8>> = c.iter().map(|h| nm.bytes(*h)).collect();
                rename(cols, names.as_slice())
            }
            None => cols,
        })
    }
}

/// `cols` renamed by a column list (a list of another length: its
/// names, without types).
fn rename(cols: AVec<Col>, names: &[AVec<u8>]) -> AVec<Col> {
    names
        .iter()
        .enumerate()
        .map(|(i, n)| Col {
            name: n.clone(),
            decl: if cols.len() == names.len() {
                cols.as_slice().get(i).and_then(|c| c.decl.clone())
            } else {
                None
            },
            hidden: false,
            #[cfg(feature = "nested_from")]
            nest: None,
        })
        .collect()
}

/// A FROM source's schema qualifier as written.
fn schema_of(f: &FromSource, arena: &Arena) -> Option<AVec<u8>> {
    #[cfg(feature = "attach")]
    if let Some(s) = f.schema {
        return Some(copy_vec(handle_bytes(arena, s)));
    }
    let _ = arena;
    if f.in_temp {
        return Some(copy_vec(b"temp"));
    }
    if f.qualified {
        return Some(copy_vec(b"main"));
    }
    None
}

/// A column reference's source column (for a rowid, the INTEGER
/// PRIMARY KEY or `rowid` itself).
fn resolve(srcs: &[Src], table: Option<&[u8]>, name: &[u8]) -> Option<Col> {
    let mut pick = srcs
        .iter()
        .filter(|s| table.is_none_or(|t| eq_ci(s.key.as_slice(), t)));
    let first = pick.clone().next();
    #[cfg(feature = "nested_from")]
    let _ = &mut pick;
    // The sources inside a parenthesised join answer first (v0.17).
    #[cfg(feature = "nested_from")]
    let hit = srcs.iter().find_map(|s| {
        let inside = |c: &&Col| {
            c.nest
                .as_ref()
                .is_some_and(|n| n.matches(table, name, 0) && n.kind != NestKind::Rowid)
        };
        let own = |c: &&Col| {
            table.is_none_or(|t| eq_ci(s.key.as_slice(), t))
                && (table.is_some() || c.nest.is_none())
                && eq_ci(c.name.as_slice(), name)
        };
        (s.cols.iter().find(inside)).or_else(|| s.cols.iter().find(own))
    });
    #[cfg(not(feature = "nested_from"))]
    let hit = pick.find_map(|s| s.cols.iter().find(|c| eq_ci(c.name.as_slice(), name)));
    if let Some(c) = hit {
        return Some(c.clone());
    }
    if is_rowid(name) {
        #[cfg(feature = "nested_from")]
        if let Some(c) = srcs
            .iter()
            .flat_map(|s| s.cols.iter())
            .find(|c| c.nest.as_ref().is_some_and(|n| n.matches(table, name, 0)))
        {
            return Some(c.clone());
        }
        return first?.rowid.clone();
    }
    None
}

/// Whether column `name` of source `k` is a USING (or NATURAL) column
/// joining it to the sources before it.
fn joined(srcs: &[Src], k: usize, name: &[u8]) -> bool {
    let has = |s: &Src| s.cols.iter().any(|c| eq_ci(c.name.as_slice(), name));
    srcs.get(k).is_some_and(|s| {
        s.using.iter().any(|u| eq_ci(u.as_slice(), name))
            || (s.natural && has(s) && srcs[..k].iter().any(has))
    })
}

/// A parenthesised join's columns (v0.17, `nested_from`), as
/// `nested::expand` lays them out.
#[cfg(feature = "nested_from")]
fn nested(srcs: &[Src]) -> AVec<Col> {
    let mut cols: AVec<Col> = AVec::new();
    let mut nest: AVec<Nest> = AVec::new();
    for (k, s) in srcs.iter().enumerate() {
        if let Some(r) = srcs.get(k + 1) {
            let names = if r.natural {
                r.cols.iter().map(|c| c.name.clone()).collect()
            } else {
                r.using.clone()
            };
            for u in names.iter().filter(|u| joined(srcs, k + 1, u.as_slice())) {
                let decl = resolve(&srcs[..=k], None, u.as_slice()).and_then(|c| c.decl);
                cols.push(col(u.as_slice(), decl));
                nest.push(Nest {
                    table: AVec::new(),
                    db: 0,
                    name: u.clone(),
                    kind: NestKind::Using,
                    quiet: false,
                });
            }
        }
        for c in s.cols.iter().filter(|c| !c.hidden) {
            let n = c.name.as_slice();
            let quiet = joined(srcs, k, n) || (k + 1 < srcs.len() && joined(srcs, k + 1, n));
            nest.push(match &c.nest {
                Some(i) if i.kind == NestKind::Rowid => continue,
                Some(i) => Nest {
                    kind: NestKind::Column,
                    quiet: i.quiet || quiet,
                    ..i.clone()
                },
                None => Nest {
                    table: s.key.clone(),
                    db: 0,
                    name: c.name.clone(),
                    kind: NestKind::Column,
                    quiet,
                },
            });
            cols.push(c.plain());
        }
        if let Some(r) = &s.rowid
            && let Some(n) =
                crate::nested::rowid_alias(|n| s.cols.iter().any(|c| eq_ci(c.name.as_slice(), n)))
        {
            cols.push(col(n, r.decl.clone()));
            nest.push(Nest {
                table: s.key.clone(),
                db: 0,
                name: copy_vec(n),
                kind: NestKind::Rowid,
                quiet: false,
            });
        }
    }
    let mut names: AVec<AVec<u8>> = cols.iter().map(|c| c.name.clone()).collect();
    crate::nested::settle(names.as_mut_slice(), nest.as_mut_slice());
    for (c, (name, n)) in cols
        .as_mut_slice()
        .iter_mut()
        .zip(names.as_slice().iter().zip(nest.as_slice()))
    {
        c.name = name.clone();
        c.nest = Some(n.clone());
    }
    cols
}

impl<S: Storage> Statement<'_, S> {
    /// Work out this statement's column names and types (see the
    /// module documentation), fitted to `width` columns.
    pub(super) fn compute_col_meta(&self, width: usize) -> ColMeta {
        let mut cols = match self.is_explain() {
            2 => [&b"id"[..], b"parent", b"notused", b"detail"]
                .iter()
                .map(|n| col(n, None))
                .collect(),
            1 => [
                &b"addr"[..],
                b"opcode",
                b"p1",
                b"p2",
                b"p3",
                b"p4",
                b"p5",
                b"comment",
            ]
            .iter()
            .map(|n| col(n, None))
            .collect(),
            _ => self.text_cols(),
        };
        // (A shape the rules above miss names its extra columns by
        // position rather than leave them unnamed.)
        cols.truncate(width);
        let mut names = AVec::new();
        let mut decls = AVec::new();
        for i in 0..width {
            match cols.as_slice().get(i) {
                Some(c) => {
                    names.push(c.name.clone());
                    decls.push(c.decl.clone());
                }
                None => {
                    names.push(numbered(i + 1));
                    decls.push(None);
                }
            }
        }
        ColMeta { names, decls }
    }

    /// The columns of the statement's text, parsed again (a routed
    /// statement keeps no syntax tree of its own).
    fn text_cols(&self) -> AVec<Col> {
        let text = handle_bytes(&self.arena, self.sql_text);
        let cfg = &self.conn.cfg;
        let arena = Arena::new(Scope::Statement, cfg.stmt_init, cfg.stmt_max)
            .with_functions(&self.conn.env.notes);
        let lim = self.conn.lim();
        #[cfg(feature = "params")]
        let ast = crate::sql::parse_params::<()>(text, &arena, lim).map(|(a, _)| a);
        #[cfg(not(feature = "params"))]
        let ast = crate::sql::parse::<()>(text, &arena, lim);
        let Ok(ast) = ast else {
            return AVec::new();
        };
        let mut nm = Namer {
            conn: &*self.conn,
            arena: &arena,
            ctes: AVec::new(),
            depth: 0,
        };
        nm.top(&ast)
    }
}
