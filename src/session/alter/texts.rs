//! ALTER TABLE and the TEMP database's views and triggers (v0.17,
//! leaf feature `temp_triggers`; #97).
//!
//! A TEMP view or trigger may read and write every database, so the
//! pin edits the TEMP schema's texts whichever database the altered
//! table is in, and all of them must resolve before and after.
//! `trace_view` and `trace_trigger` find a text's edits by planning it
//! on one connection, which has one namespace. So such a text is
//! planned on a scratch connection that holds an empty copy of each
//! table and view it reaches, under a name that says which database it
//! is in (`Env::scratch_name`), and the text names those
//! (`Env::rename`). The planner calls each by its own name again
//! (`scratch_source`), so column qualifiers and aliases resolve as
//! they do in the original, and the edits' positions are mapped back
//! (`Renamed::back`).

use super::super::attach::{ident, schema_tok};
use super::super::temp::{
    Kind, ast_names, is_cte, is_temp_schema_name, mem_err, run_temp, tok_index,
};
use super::super::trigger::xdb::{Left, Nest, XDB_TEMP, spans, step_text, xdb_enter, xdb_leave};
use super::super::*;
use super::{
    AlterOp, Change, Ed, Row, Second, apply, copy_vec, err, quoted, reads_twice, schema_rows,
    tok_end, view_edits, write_rows,
};
use crate::arena::ABytes;
use crate::error::on_err;
use crate::query::SourceDesc;
use crate::sql::lexer::Token;
use crate::sql::parser::Limits;
use crate::storage::{MemError, MemStorage};
use alloc::rc::Rc;

type Boxed<'x, T> = core::pin::Pin<Box<dyn core::future::Future<Output = T> + 'x>>;

/// The TEMP database's place in `Env::dbs`.
const TEMP: usize = 0;
const MAIN: usize = 1;

/// What the connection's databases hold, for the names a TEMP text
/// may use, in the pin's search order: TEMP, main, then the attached.
#[derive(Debug, Clone)]
pub(in crate::session) struct Env {
    dbs: AVec<Db>,
    /// The connection's notes, which hold the functions the application
    /// defined (`functions`): a text may call one.
    notes: Rc<crate::error::Notes>,
}

#[derive(Debug, Clone)]
struct Db {
    name: AVec<u8>,
    /// `Connection::db_id`.
    id: u32,
    objs: AVec<Obj>,
}

#[derive(Debug, Clone)]
struct Obj {
    name: AVec<u8>,
    what: What,
}

#[derive(Debug, Clone)]
enum What {
    Table {
        cols: AVec<AVec<u8>>,
        alias: Option<usize>,
        rowid: bool,
    },
    View {
        sql: AVec<u8>,
    },
    /// A virtual table: its module and what it declares.
    #[cfg(feature = "vtab")]
    Vtab {
        module: AVec<u8>,
        tab: Box<crate::vtab::VTab>,
    },
}

/// One object a text reaches: a table or view (`Db::objs`), or a
/// database's schema table under the name the text gave it.
#[derive(Debug, Clone)]
enum Need {
    Obj(usize, usize),
    Schema(usize, AVec<u8>),
}

/// A text under the scratch connection's names.
struct Renamed {
    text: AVec<u8>,
    /// Each replaced name: where it is now (start, end), and where it
    /// was (the name token's start and end).
    moved: AVec<(usize, usize, usize, usize)>,
    needs: AVec<Need>,
    /// The database of the table or view a trigger is on.
    on: Option<usize>,
}

impl Renamed {
    /// `e` (of `text`) as an edit of the original text.
    fn back(&self, e: &Ed) -> Ed {
        let mut shift = 0isize;
        for &(start, end, from, to) in self.moved.iter() {
            if e.at >= end {
                shift = to as isize - end as isize;
            } else if e.at >= start {
                return Ed {
                    at: from,
                    end: to,
                    text: e.text.clone(),
                };
            }
        }
        Ed {
            at: e.at.saturating_add_signed(shift),
            end: e.end.saturating_add_signed(shift),
            text: e.text.clone(),
        }
    }
}

fn db_of<T: Storage>(c: &Connection<T>, name: &[u8]) -> Db {
    let ca = &c.catalog_arena;
    let mut objs = AVec::new();
    for t in c.catalog.tables.iter() {
        let mut cols = AVec::new();
        for col in t.columns.iter() {
            cols.push(copy_vec(handle_bytes(ca, col.name)));
        }
        objs.push(Obj {
            name: copy_vec(handle_bytes(ca, t.name)),
            what: What::Table {
                cols,
                alias: t.rowid_alias,
                rowid: t.has_rowid(),
            },
        });
    }
    for v in c.catalog.views.iter() {
        objs.push(Obj {
            name: copy_vec(handle_bytes(ca, v.name)),
            what: What::View {
                sql: copy_vec(handle_bytes(ca, v.sql)),
            },
        });
    }
    #[cfg(feature = "vtab")]
    for v in c.catalog.vtabs.iter() {
        // (`vtab_named`: with the columns an fts4 table takes from its
        // content table.)
        if let Some(Ok((tab, _))) = c.vtab_named(handle_bytes(ca, v.name)) {
            objs.push(Obj {
                name: copy_vec(handle_bytes(ca, v.name)),
                what: What::Vtab {
                    module: copy_vec(handle_bytes(ca, v.module)),
                    tab: Box::new(tab),
                },
            });
        }
    }
    Db {
        name: copy_vec(name),
        id: c.db_id,
        objs,
    }
}

/// The database number a qualified column's source has
/// (`SourceDesc::db`), for `Env::dbs[i]`.
fn db_no(i: usize) -> u8 {
    match i {
        TEMP => 2,
        MAIN => 1,
        _ => u8::try_from(i + 2).unwrap_or(u8::MAX),
    }
}

/// The scratch connection's name for `name` of `Env::dbs[db]`. (No
/// other name reaches that connection, but those a text uses for an
/// object no database has.)
fn scratch_name(db: usize, name: &[u8]) -> AVec<u8> {
    let mut v = AVec::new();
    v.push(1);
    super::super::pragma::dec(db as i64, &mut v);
    v.push(1);
    v.extend_from_slice(name);
    v
}

/// The database (`Env::dbs`) and own name of a `scratch_name`.
fn split_name(name: &[u8]) -> Option<(usize, &[u8])> {
    let rest = name.strip_prefix(&[1])?;
    let end = rest.iter().position(|b| *b == 1)?;
    let db = core::str::from_utf8(rest.get(..end)?).ok()?.parse().ok()?;
    Some((db, rest.get(end + 1..)?))
}

/// The own name of an object named as the scratch connection names it
/// (any other name is its own).
pub(super) fn own_name(name: &[u8]) -> &[u8] {
    split_name(name).map_or(name, |x| x.1)
}

/// On the scratch connection, whose databases are named `dbs`: a FROM
/// source `desc` read by the scratch name `table` answers to its own
/// name and database.
pub(in crate::session) fn scratch_source(desc: &mut SourceDesc, table: &[u8], dbs: &[AVec<u8>]) {
    let Some((db, name)) = split_name(table) else {
        return;
    };
    if desc.qualifier.as_slice() == table {
        desc.qualifier = copy_vec(name);
    }
    desc.db = db_no(db);
    desc.dbname = dbs.get(db).cloned().unwrap_or_default();
}

impl Env {
    /// The database and place of the object `name` (`q`: its written
    /// schema): in database `own` alone when the text is stored there,
    /// else in the pin's search order.
    fn find(&self, q: Option<&[u8]>, name: &[u8], own: Option<usize>) -> Option<(usize, usize)> {
        self.dbs.iter().enumerate().find_map(|(i, d)| {
            let here = match q {
                Some(q) => eq_ci(d.name.as_slice(), q),
                None => own.is_none_or(|o| o == i),
            };
            let at = d.objs.iter().position(|o| eq_ci(o.name.as_slice(), name));
            at.filter(|_| here).map(|o| (i, o))
        })
    }

    /// The TEMP view `name` now has the text `new`.
    fn set_temp_view(&mut self, name: &[u8], new: &[u8]) {
        let temp = self.dbs.as_mut_slice().get_mut(TEMP);
        for o in temp.into_iter().flat_map(|d| d.objs.as_mut_slice()) {
            if let What::View { sql } = &mut o.what
                && eq_ci(o.name.as_slice(), name)
            {
                *sql = copy_vec(new);
            }
        }
    }

    /// What `name` is, and its scratch name (`None`: no database has
    /// it, or it is no object of one).
    fn need(&self, q: Option<&[u8]>, name: &[u8], own: Option<usize>) -> Option<(usize, Need)> {
        if let Some((d, o)) = self.find(q, name, own) {
            return Some((d, Need::Obj(d, o)));
        }
        let temp = is_temp_schema_name(name);
        if !temp && !Catalog::is_schema_name(name) {
            return None;
        }
        let d = match q {
            Some(q) => self.dbs.iter().position(|d| eq_ci(d.name.as_slice(), q))?,
            None if temp => TEMP,
            None => own.unwrap_or(MAIN),
        };
        Some((d, Need::Schema(d, copy_vec(name))))
    }

    fn name_of(&self, n: &Need) -> AVec<u8> {
        match n {
            Need::Obj(d, o) => {
                let obj = self
                    .dbs
                    .as_slice()
                    .get(*d)
                    .and_then(|x| x.objs.as_slice().get(*o));
                scratch_name(*d, obj.map_or(&[], |o| o.name.as_slice()))
            }
            Need::Schema(d, n) => scratch_name(*d, n.as_slice()),
        }
    }

    /// `sql`, a CREATE VIEW or CREATE TRIGGER, with every table and
    /// view it names under its scratch name. `own`: the database whose
    /// objects alone it may name (`None`: the TEMP one's, which may
    /// name any).
    fn rename(
        &self,
        sql: &[u8],
        own: Option<usize>,
        arena: &Arena,
        mut lim: Limits,
    ) -> Result<Renamed, MemError> {
        lim.temp_trigger = own.is_none();
        let mut found: AVec<(usize, usize, AVec<u8>)> = AVec::new();
        let mut needs = AVec::new();
        let mut on = None;
        // One name: its token `h`, among `toks`, whose offsets are
        // `shift` off the text's.
        let mut one = |h: ABytes, toks: &[Token], shift: isize| -> Option<usize> {
            let i = tok_index(toks, h)?;
            let q = schema_tok(toks, i);
            let (d, need) = self.need(
                q.and_then(|k| ident(toks, k, arena)),
                handle_bytes(arena, h),
                own,
            )?;
            let place = |i: usize| toks.get(i).and_then(|t| t.offset.checked_add_signed(shift));
            found.push((place(q.unwrap_or(i))?, place(i)?, self.name_of(&need)));
            needs.push(need);
            Some(d)
        };
        let (ast, toks) = crate::sql::parser::parse_with_tokens::<MemError>(sql, arena, lim)?;
        let mut all = |ast: &Ast, toks: &[Token], shift: isize| {
            let (mut names, mut ctes) = (AVec::new(), AVec::new());
            ast_names(ast, &mut names, &mut ctes);
            for (k, (h, kind)) in names.iter().enumerate() {
                let n = handle_bytes(arena, *h);
                let cte = tok_index(toks, *h).is_some_and(|i| schema_tok(toks, i).is_none())
                    && is_cte(ctes.as_slice(), k, n, arena);
                // (`FROM f(...)` may be a virtual table's name.)
                let object = match kind {
                    Kind::Object => true,
                    #[cfg(feature = "vtab")]
                    Kind::Func => self.find(None, n, own).is_some_and(|(d, o)| {
                        let db = self.dbs.as_slice().get(d);
                        let obj = db.and_then(|x| x.objs.as_slice().get(o));
                        obj.is_some_and(|o| matches!(o.what, What::Vtab { .. }))
                    }),
                    _ => false,
                };
                if object && !cte {
                    one(*h, toks, shift);
                }
            }
        };
        if let Ast::CreateTrigger(ct) = &ast {
            for (when, a, b) in spans(ct.when, ct.steps.as_slice()).iter() {
                let text = step_text(sql, *when, *a, *b);
                let (step, stoks) = crate::sql::parser::parse_trigger_step_tokens::<MemError>(
                    text.as_slice(),
                    arena,
                    lim,
                )?;
                let pre = (text.len() + *a).saturating_sub(*b);
                all(&step, stoks.as_slice(), *a as isize - pre as isize);
            }
            on = one(ct.table, toks.as_slice(), 0);
        } else {
            all(&ast, toks.as_slice(), 0);
        }
        crate::arena::sort_by(found.as_mut_slice(), &mut |a, b| a.0.cmp(&b.0));
        let mut out = Renamed {
            text: AVec::new(),
            moved: AVec::new(),
            needs,
            on,
        };
        let mut pos = 0usize;
        for (a, at, name) in found.iter() {
            if *a < pos {
                continue;
            }
            let end = tok_end(sql, *at);
            out.text.extend_from_slice(sql.get(pos..*a).unwrap_or(&[]));
            let start = out.text.len();
            out.text
                .extend_from_slice(quoted(name.as_slice()).as_slice());
            out.moved.push((start, out.text.len(), *at, end));
            pos = end;
        }
        out.text.extend_from_slice(sql.get(pos..).unwrap_or(&[]));
        Ok(out)
    }

    /// The scratch connection's CREATE statement for `n`, and what
    /// that one names (a text that doesn't parse makes no object: what
    /// reads it doesn't resolve either).
    #[allow(clippy::type_complexity)]
    fn create(
        &self,
        n: &Need,
        arena: &Arena,
        lim: Limits,
    ) -> Result<Option<(AVec<u8>, AVec<Need>)>, MemError> {
        let name = quoted(self.name_of(n).as_slice());
        let obj = match n {
            Need::Obj(d, o) => self
                .dbs
                .as_slice()
                .get(*d)
                .and_then(|x| Some((*d, x.objs.as_slice().get(*o)?))),
            Need::Schema(..) => None,
        };
        let Some((d, obj)) = obj else {
            let mut sql = copy_vec(b"CREATE TABLE ");
            sql.extend_from_slice(name.as_slice());
            sql.extend_from_slice(b"(type,name,tbl_name,rootpage,sql)");
            return Ok(Some((sql, AVec::new())));
        };
        match &obj.what {
            What::Table { cols, alias, rowid } => {
                let mut sql = copy_vec(b"CREATE TABLE ");
                sql.extend_from_slice(name.as_slice());
                for (i, c) in cols.iter().enumerate() {
                    sql.push(if i == 0 { b'(' } else { b',' });
                    sql.extend_from_slice(quoted(c.as_slice()).as_slice());
                    if *alias == Some(i) {
                        sql.extend_from_slice(b" INTEGER PRIMARY KEY");
                    } else if !rowid && i == 0 {
                        sql.extend_from_slice(b" PRIMARY KEY");
                    }
                }
                sql.extend_from_slice(if *rowid { b")" } else { b") WITHOUT ROWID" });
                Ok((!cols.is_empty()).then_some((sql, AVec::new())))
            }
            // `Texts::connect` declares it.
            #[cfg(feature = "vtab")]
            What::Vtab { .. } => Ok(None),
            What::View { sql } => {
                let Ok(body) =
                    self.rename(sql.as_slice(), Some(d).filter(|d| *d != TEMP), arena, lim)
                else {
                    return Ok(None);
                };
                let (Ast::CreateView { name: vh, .. }, toks) =
                    crate::sql::parser::parse_with_tokens::<MemError>(
                        body.text.as_slice(),
                        arena,
                        lim,
                    )?
                else {
                    return Ok(None);
                };
                let at = tok_index(toks.as_slice(), vh)
                    .and_then(|i| toks.as_slice().get(i))
                    .map_or(0, |t| t.offset);
                let mut out = copy_vec(b"CREATE VIEW ");
                out.extend_from_slice(name.as_slice());
                let end = tok_end(body.text.as_slice(), at);
                out.extend_from_slice(body.text.as_slice().get(end..).unwrap_or(&[]));
                Ok(Some((out, body.needs)))
            }
        }
    }
}

/// What `Texts::trace` finds.
struct Traced {
    eds: AVec<Ed>,
    /// It is a trigger on a table or view of the altered database.
    on: bool,
    second: Second,
}

/// The TEMP texts an ALTER TABLE edits, and where they resolve.
pub(in crate::session) struct Texts {
    env: Env,
    /// The altered table's database.
    db: usize,
    /// The scratch connection, and what it holds.
    scratch: Box<Connection<MemStorage>>,
    made: AVec<AVec<u8>>,
    /// `PRAGMA legacy_alter_table`: RENAME TO edits and resolves no
    /// body, and none is resolved after an ALTER.
    legacy: bool,
}

impl Texts {
    /// `None`: no TEMP text to edit. `id`: the altered table's database
    /// (`Connection::db_id`; `None`: the TEMP one).
    pub(super) async fn open<E>(
        env: Option<Env>,
        id: Option<u32>,
        legacy: bool,
    ) -> Result<Option<Self>, E> {
        let Some(env) = env else {
            return Ok(None);
        };
        let db = match id {
            None => TEMP,
            Some(id) => env
                .dbs
                .iter()
                .skip(MAIN)
                .position(|d| d.id == id)
                .map_or(usize::MAX, |i| i + MAIN),
        };
        let scratch = scratch(&env).await.map_err(mem_err)?;
        Ok(Some(Texts {
            env,
            db,
            scratch,
            made: AVec::new(),
            legacy,
        }))
    }

    /// The altered table's database now holds what `c` does.
    pub(super) async fn refresh<T: Storage>(&mut self, c: &Connection<T>) -> Result<(), T::Error> {
        if let Some(d) = self.env.dbs.as_mut_slice().get_mut(self.db) {
            *d = db_of(c, d.name.as_slice());
        }
        self.scratch = scratch(&self.env).await.map_err(mem_err)?;
        self.made.clear();
        Ok(())
    }

    /// Bring what a text needs to the scratch connection.
    async fn make(&mut self, needs: AVec<Need>, arena: &Arena) -> Result<(), MemError> {
        let mut work = needs;
        while let Some(n) = work.pop() {
            let name = self.env.name_of(&n);
            if self.made.iter().any(|m| m.as_slice() == name.as_slice()) {
                continue;
            }
            self.made.push(name);
            if let Some((sql, more)) = self.env.create(&n, arena, self.scratch.lim())? {
                run_temp(&mut self.scratch, sql.as_slice()).await?;
                for n in more.into_iter() {
                    work.push(n);
                }
            }
        }
        #[cfg(feature = "vtab")]
        self.connect()?;
        Ok(())
    }

    /// Declare the virtual tables among `made` in the scratch
    /// connection: only its catalog has them (no text is run), so each
    /// CREATE there forgets them. Their hidden columns keep their names,
    /// an FTS table's own one included.
    #[cfg(feature = "vtab")]
    fn connect(&mut self) -> Result<(), MemError> {
        for (i, d) in self.env.dbs.iter().enumerate() {
            for o in d.objs.iter() {
                let What::Vtab { module, tab } = &o.what else {
                    continue;
                };
                let name = scratch_name(i, o.name.as_slice());
                let c = &mut *self.scratch;
                if !self.made.iter().any(|m| m.as_slice() == name.as_slice())
                    || c.catalog
                        .find_vtab(&c.catalog_arena, name.as_slice())
                        .is_some()
                {
                    continue;
                }
                let ca = &c.catalog_arena;
                c.catalog.vtabs.push(crate::schema::VtabDef {
                    name: ca.alloc_copy_handle(name.as_slice())?,
                    sql: ca.alloc_copy_handle(&[])?,
                    module: ca.alloc_copy_handle(module.as_slice())?,
                    args: AVec::new(),
                    tab: Ok((**tab).clone()),
                });
            }
        }
        Ok(())
    }

    /// Trace the TEMP view's or trigger's text `sql` for `op` on
    /// `table` of the altered database.
    async fn trace(
        &mut self,
        sql: &[u8],
        trigger: bool,
        table: &[u8],
        op: &AlterOp,
    ) -> Result<Traced, MemError> {
        let c = &self.scratch;
        let arena = Arena::new(Scope::Statement, c.cfg.stmt_init, c.cfg.stmt_max)
            .with_functions(&c.env.notes);
        let r = self.env.rename(sql, None, &arena, c.lim())?;
        let bare = self.legacy && matches!(op, AlterOp::Rename { .. });
        if !bare {
            self.make(r.needs.clone(), &arena).await?;
        }
        let tn = scratch_name(self.db, table);
        let (tn, text) = (tn.as_slice(), r.text.as_slice());
        let (found, second) = if trigger {
            self.scratch.trace_trigger(&arena, text, tn, op, bare)?
        } else if bare {
            (AVec::new(), Second::Fine)
        } else {
            let (from, hits, strings) = self.scratch.trace_view(&arena, b"", text, tn)?;
            let second = if reads_twice(text, hits.as_slice(), op) {
                Second::Fine
            } else {
                Second::Resolves
            };
            let eds = view_edits(text, from.as_slice(), hits.as_slice(), strings, op);
            (eds, second)
        };
        let mut eds = AVec::new();
        for e in found.iter() {
            eds.push(r.back(e));
        }
        Ok(Traced {
            second,
            eds,
            on: r.on == Some(self.db),
        })
    }

    /// `row`, of a TEMP view or trigger, as `op` on `table` leaves it:
    /// its `tbl_name` and text.
    pub(in crate::session) async fn edit<E>(
        &mut self,
        row: &Row,
        table: &[u8],
        op: &AlterOp,
    ) -> Result<(AVec<u8>, AVec<u8>), E> {
        let sql = row.sql.as_ref().map_or(&[][..], |s| s.as_slice());
        let trigger = eq_ci(row.ty.as_slice(), b"trigger");
        let r = self.trace(sql, trigger, table, op).await;
        // (The pin's UPDATE of the `tbl_name` of the renamed table's TEMP
        // triggers resolves each once more, before it edits its text.)
        let Traced { eds, on, second } = on_err!(r, e => {
            let own = trigger && self.db != TEMP && matches!(op, AlterOp::Rename { .. });
            let own = own && eq_ci(row.tbl.as_slice(), table);
            self.name_in(e, row, if own { " after rename" } else { "" });
        })
        .map_err(mem_err)?;
        // RENAME TO of a TEMP table gives every trigger on a table of
        // that name the new `tbl_name`, whichever database it is in,
        // and the pin then fails to read the one on another's.
        if trigger
            && !on
            && self.db == TEMP
            && matches!(op, AlterOp::Rename { .. })
            && eq_ci(row.tbl.as_slice(), table)
        {
            return Err(err(SchemaKind::UnknownTable));
        }
        let tbl = match op {
            AlterOp::Rename { new } if on && eq_ci(row.tbl.as_slice(), table) => new.clone(),
            _ => row.tbl.clone(),
        };
        let edited = !eds.is_empty();
        let out = apply(sql, eds);
        if edited && self.db == TEMP {
            // The pin's second pass (`Connection::read_twice`). (The
            // columns are still the old ones here.)
            match second {
                Second::Fine => {}
                Second::Resolves => {
                    let r = self.check(out.as_slice(), trigger).await;
                    on_err!(r, e => self.name_in(e, row, ""))?;
                }
                Second::Fails => return Err(err(SchemaKind::UnknownColumn)),
            }
        }
        Ok((tbl, out))
    }

    /// The error of `row`'s text names it, and `when` it was met.
    #[cfg(feature = "error_text")]
    fn name_in<E>(&self, e: &Error<E>, row: &Row, when: &str) {
        let ty = Nm(row.ty.as_slice());
        let n = Nm(row.name.as_slice());
        self.env
            .notes
            .within(e, format_args!("error in {ty} {n}{when}: "));
    }

    /// `row`'s text, now `sql`, must still resolve after `op`.
    async fn check_after<E>(&mut self, row: &Row, sql: &[u8], op: &AlterOp) -> Result<(), E> {
        #[cfg(not(feature = "error_text"))]
        let _ = op;
        if self.legacy {
            return Ok(());
        }
        let r = self.check(sql, eq_ci(row.ty.as_slice(), b"trigger")).await;
        on_err!(r, e => {
            let when = match op.after() {
                "rename" => " after rename",
                _ => " after drop column",
            };
            self.name_in(e, row, when);
        })
    }

    /// The TEMP view or trigger of text `sql` must resolve.
    pub(super) async fn check<E>(&mut self, sql: &[u8], trigger: bool) -> Result<(), E> {
        let op = AlterOp::Drop {
            col: usize::MAX,
            name: AVec::new(),
        };
        let r = self.trace(sql, trigger, &[], &op).await;
        r.map(|_| ()).map_err(mem_err)
    }
}

async fn scratch(env: &Env) -> Result<Box<Connection<MemStorage>>, MemError> {
    let open: Boxed<'_, Result<Connection<MemStorage>, MemError>> =
        Box::pin(Connection::open(MemStorage::new(), Config::tiny()));
    let mut c = Box::new(open.await?);
    let mut names = AVec::new();
    for d in env.dbs.iter() {
        names.push(d.name.clone());
    }
    c.trig.scratch = Some(names);
    c.env.notes = Rc::clone(&env.notes);
    Ok(c)
}

/// Whether a schema row is a view's or a trigger's.
pub(in crate::session) fn is_text(row: &Row) -> bool {
    row.sql.is_some() && (eq_ci(row.ty.as_slice(), b"view") || eq_ci(row.ty.as_slice(), b"trigger"))
}

/// The TEMP schema's side of an ALTER TABLE of another database's
/// table: its rows, and those the ALTER changed.
pub(in crate::session) struct TempSide {
    texts: Texts,
    rows: AVec<Row>,
    changed: AVec<Change>,
}

impl<S: Storage> Connection<S> {
    /// Main's connection, when an attached one runs in its place.
    pub(in crate::session) fn main_mut(&mut self) -> Option<&mut Connection<S>> {
        if self.rot.is_none() {
            return Some(self);
        }
        let r = self.rot.as_deref_mut()?;
        let a = r.att.as_mut_slice().get_mut(r.db)?;
        Some(&mut *a.conn)
    }

    /// What every database holds, for an ALTER TABLE (`None`: the TEMP
    /// one has no view or trigger).
    pub(in crate::session) fn alter_env(&self) -> Option<Env> {
        let tc = self.trigger_db()?;
        let c = &tc.catalog;
        if c.triggers.is_empty() && c.views.is_empty() && c.tables.is_empty() {
            return None;
        }
        let mut dbs = AVec::new();
        dbs.push(db_of(tc, b"temp"));
        match &self.rot {
            Some(r) => {
                if let Some(a) = r.att.as_slice().get(r.db) {
                    dbs.push(db_of(&a.conn, b"main"));
                }
                for (i, a) in r.att.iter().enumerate() {
                    let c = if i == r.db { self } else { &*a.conn };
                    dbs.push(db_of(c, a.name.as_slice()));
                }
            }
            None => {
                dbs.push(db_of(self, b"main"));
                for a in self.attached.iter() {
                    dbs.push(db_of(&a.conn, a.name.as_slice()));
                }
            }
        }
        Some(Env {
            dbs,
            notes: Rc::clone(&self.env.notes),
        })
    }

    /// Before an ALTER TABLE of this database's `table`: every TEMP
    /// view and trigger must resolve, and its text is edited.
    pub(in crate::session) async fn alter_temp(
        &mut self,
        table: &[u8],
        op: &AlterOp,
        legacy: bool,
    ) -> Result<Option<TempSide>, S::Error> {
        let Some(mut texts) = Texts::open(self.alter_env(), Some(self.db_id), legacy).await? else {
            return Ok(None);
        };
        let Some(tc) = self.main_mut().and_then(|m| m.temp.as_deref_mut()) else {
            return Ok(None);
        };
        let rows = schema_rows(tc).await.map_err(mem_err)?;
        let arena = Arena::new(Scope::Statement, tc.cfg.stmt_init, tc.cfg.stmt_max)
            .with_functions(&tc.env.notes);
        let mut changed = AVec::new();
        for (i, row) in rows.iter().enumerate() {
            let (tbl, sql) = if is_text(row) {
                texts.edit(row, table, op).await?
            } else if let (Some(sql), false) = (&row.sql, matches!(op, AlterOp::Rename { .. })) {
                // A TEMP table or index has only its strings in double
                // quotes rewritten.
                arena.reset();
                let new = tc
                    .edit_own(row, sql.as_slice(), b"", op, false, &arena)
                    .map_err(mem_err)?;
                (row.tbl.clone(), new.unwrap_or_else(|| sql.clone()))
            } else {
                continue;
            };
            let same = row
                .sql
                .as_ref()
                .is_some_and(|s| s.as_slice() == sql.as_slice())
                && tbl.as_slice() == row.tbl.as_slice();
            if !same {
                changed.push((i, row.name.clone(), tbl, Some(sql)));
            }
        }
        Ok(Some(TempSide {
            texts,
            rows,
            changed,
        }))
    }

    /// After it: every TEMP view and trigger must still resolve. Then
    /// the TEMP schema's rows are written, in the statement's frame.
    pub(in crate::session) async fn alter_temp_end(
        &mut self,
        t: TempSide,
        op: &AlterOp,
    ) -> Result<(), S::Error> {
        let TempSide {
            mut texts,
            rows,
            changed,
        } = t;
        for (i, name, _, sql) in changed.iter() {
            if let (Some(sql), Some(row)) = (sql, rows.as_slice().get(*i))
                && eq_ci(row.ty.as_slice(), b"view")
            {
                texts.env.set_temp_view(name.as_slice(), sql.as_slice());
            }
        }
        texts.refresh(self).await?;
        for (i, row) in rows.iter().enumerate().filter(|(_, r)| is_text(r)) {
            let sql = match changed.iter().find(|c| c.0 == i) {
                Some(c) => c.3.as_ref(),
                None => row.sql.as_ref(),
            };
            texts
                .check_after(row, sql.map_or(&[], |s| s.as_slice()), op)
                .await?;
        }
        let env = texts.env;
        if let Some(m) = self.main_mut().filter(|_| !changed.is_empty()) {
            let join = m.xdb_join(XDB_TEMP);
            let Some(tc) = m.temp.as_deref_mut() else {
                return Ok(());
            };
            let mut e = xdb_enter(tc, Nest::default(), join);
            let joined = e.joined.take();
            let r = write_rows(tc, rows.as_slice(), changed.as_slice(), None).await;
            xdb_leave(tc, e);
            m.xdb_note(joined, Left::default(), false);
            r.map_err(mem_err)?;
        }
        self.rebind(&env).await
    }

    /// The TEMP database's own texts, for an ALTER TABLE of its table
    /// (`TrigState::env`, which main gave it).
    pub(in crate::session) async fn own_texts(
        &mut self,
        legacy: bool,
    ) -> Result<Option<Texts>, S::Error> {
        let env = self.trig.env.take();
        Texts::open(env.filter(|_| self.is_temp), None, legacy).await
    }

    /// After it: they must still resolve.
    pub(in crate::session) async fn own_texts_end(
        &mut self,
        mut texts: Texts,
        op: &AlterOp,
    ) -> Result<(), S::Error> {
        texts.refresh(self).await?;
        for row in schema_rows(self).await?.iter().filter(|r| is_text(r)) {
            let sql = row.sql.as_ref().map_or(&[][..], |s| s.as_slice());
            texts.check_after(row, sql, op).await?;
        }
        self.bind_again(&texts.env).await
    }

    /// `rebind` for an ALTER TABLE that edits no TEMP text (ADD
    /// COLUMN).
    pub(in crate::session) async fn alter_rebind(&mut self) -> Result<(), S::Error> {
        if self.is_temp {
            return match self.trig.env.take() {
                Some(env) => self.bind_again(&env).await,
                None => Ok(()),
            };
        }
        match self.alter_env() {
            Some(env) => self.rebind(&env).await,
            None => Ok(()),
        }
    }

    /// The pin reads the TEMP schema again after an ALTER TABLE: each
    /// trigger is on the table its name finds then (`env`).
    async fn rebind(&mut self, env: &Env) -> Result<(), S::Error> {
        let Some(tc) = self.main_mut().and_then(|m| m.temp.as_deref_mut()) else {
            return Ok(());
        };
        let f: Boxed<'_, Result<(), MemError>> = Box::pin(async move {
            tc.rebuild_catalog().await?;
            tc.bind_again(env).await
        });
        f.await.map_err(mem_err)
    }

    /// `rebind`, on the TEMP database's connection. A TEMP table made
    /// after the trigger is not there yet when the pin reads the
    /// trigger's row, so it doesn't take the trigger over; if no other
    /// table has the name, the trigger is on none.
    async fn bind_again(&mut self, env: &Env) -> Result<(), S::Error> {
        let arena = Arena::new(Scope::Statement, self.cfg.stmt_init, self.cfg.stmt_max)
            .with_functions(&self.env.notes);
        let lim = self.lim();
        let mut early = env.clone();
        if let Some(d) = early.dbs.as_mut_slice().get_mut(TEMP) {
            d.objs.clear();
        }
        for row in schema_rows(self).await?.iter() {
            let ty = row.ty.as_slice();
            if eq_ci(ty, b"table") || eq_ci(ty, b"view") {
                if let Some(d) = early.dbs.as_mut_slice().get_mut(TEMP) {
                    d.objs.push(Obj {
                        name: row.name.clone(),
                        what: What::View { sql: AVec::new() },
                    });
                }
                continue;
            }
            let Some(sql) = row.sql.as_ref().filter(|_| eq_ci(ty, b"trigger")) else {
                continue;
            };
            arena.reset();
            let (Ast::CreateTrigger(ct), toks) =
                crate::sql::parser::parse_with_tokens::<S::Error>(sql.as_slice(), &arena, lim)?
            else {
                continue;
            };
            let toks = toks.as_slice();
            let q = tok_index(toks, ct.table)
                .and_then(|i| schema_tok(toks, i))
                .and_then(|k| ident(toks, k, &arena));
            let on = match early.find(q, handle_bytes(&arena, ct.table), None) {
                Some((TEMP, _)) => None,
                Some((d, _)) => early.dbs.as_slice().get(d).map(|d| d.id),
                None => Some(u32::MAX),
            };
            self.bind_trigger_to(row.name.as_slice(), on);
        }
        self.mark_foreign();
        Ok(())
    }
}
