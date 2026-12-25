//! ALTER TABLE adding and dropping NOT NULL and CHECK constraints
//! (v0.17, leaf feature `alter_constraints`).
//!
//! The pin adds or removes the constraint's text in the stored CREATE
//! TABLE and reads the schema again; no row changes. It walks that text
//! by its own token rules (`unit`, `constraint_end`: alter.c's
//! `getConstraintToken`, `getConstraint`), which this module keeps, with
//! what they do to odd definitions:
//!
//! - A constraint goes on to the next word that may start another one.
//!   The `NOT` of a foreign key's `NOT DEFERRABLE` is such a word, so
//!   dropping that key leaves text that does not parse and fails, and
//!   DROP NOT NULL on its column removes `NOT DEFERRABLE`.
//! - `CONSTRAINT a CONSTRAINT b ...` and `CONSTRAINT a DEFAULT ...` hold
//!   a name alone, which DROP CONSTRAINT removes.
//!
//! A new constraint must hold for the rows the table has.

use super::super::*;
use super::{AlterOp, copy_vec, is_kw, is_tok, quoted, tok_name, write_rows};
use crate::arena::ABytes;
use crate::error::named;
use crate::sql::ConstraintOp;
use crate::sql::lexer::{Tok, Token, token_end};

type Boxed<'x, T> = core::pin::Pin<Box<dyn core::future::Future<Output = T> + 'x>>;

/// A planned `ConstraintOp`.
#[derive(Debug, Clone)]
pub(in crate::session) enum Cons {
    /// SET NOT NULL on column `col`: its name and the new text.
    SetNotNull {
        col: usize,
        name: AVec<u8>,
        text: AVec<u8>,
    },
    DropNotNull {
        col: usize,
    },
    AddCheck {
        name: Option<AVec<u8>>,
        expr: AVec<u8>,
        text: AVec<u8>,
    },
    Drop {
        name: AVec<u8>,
    },
}

/// What a constraint walk stops at.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    Constraint,
    Not,
    Check,
    References,
    Foreign,
    /// DEFAULT, COLLATE, GENERATED or AS.
    Clause,
    /// PRIMARY or UNIQUE.
    Key,
    Comma,
    Close,
    End,
    /// Any other token, or a parenthesised group.
    Other,
}

/// A CREATE TABLE's stored text and its tokens.
struct Def<'a> {
    sql: &'a [u8],
    toks: &'a [Token],
    arena: &'a Arena,
}

impl Def<'_> {
    /// Unit `i`, and the token after it.
    fn unit(&self, i: usize) -> (Unit, usize) {
        const WORDS: [(&[u8], Unit); 11] = [
            (b"CONSTRAINT", Unit::Constraint),
            (b"NOT", Unit::Not),
            (b"CHECK", Unit::Check),
            (b"REFERENCES", Unit::References),
            (b"FOREIGN", Unit::Foreign),
            (b"DEFAULT", Unit::Clause),
            (b"COLLATE", Unit::Clause),
            (b"GENERATED", Unit::Clause),
            (b"AS", Unit::Clause),
            (b"PRIMARY", Unit::Key),
            (b"UNIQUE", Unit::Key),
        ];
        let u = match self.toks.get(i).map(|t| t.tok) {
            None | Some(Tok::Eof) => return (Unit::End, i),
            Some(Tok::Comma) => Unit::Comma,
            Some(Tok::RParen) => Unit::Close,
            Some(Tok::LParen) => return (Unit::Other, super::close_paren(self.toks, i) + 1),
            Some(_) => WORDS
                .iter()
                .find(|w| is_kw(self.toks, i, self.arena, w.0))
                .map_or(Unit::Other, |w| w.1),
        };
        (u, i + 1)
    }

    /// The token after the constraint whose first token was `first` and
    /// whose second is `i`.
    fn constraint_end(&self, mut i: usize, mut first: Unit) -> usize {
        if first == Unit::Foreign {
            i = self.constraint_end(i, Unit::Other);
            (first, i) = self.unit(i);
        }
        if first == Unit::References {
            i = self.unit(i).1;
        }
        while let (Unit::Other, next) = self.unit(i) {
            i = next;
        }
        i
    }

    /// The first token inside the definition's parentheses.
    fn body(&self) -> usize {
        self.toks
            .iter()
            .position(|t| t.tok == Tok::LParen)
            .map_or(self.toks.len(), |i| i + 1)
    }

    fn named(&self, i: usize, name: &[u8]) -> bool {
        tok_name(self.toks, i, self.arena).is_some_and(|n| eq_ci(n, name))
    }

    fn offset(&self, i: usize) -> usize {
        self.toks.get(i).map_or(self.sql.len(), |t| t.offset)
    }

    /// One past the last byte of token `i`, which may come before a
    /// constraint.
    fn end(&self, i: usize) -> usize {
        self.toks
            .get(i)
            .map_or(self.sql.len(), |t| token_end(self.sql, t))
    }

    /// Whether some constraint is called `name`.
    fn has(&self, name: &[u8]) -> bool {
        let mut i = self.body();
        loop {
            let (u, next) = self.unit(i);
            match u {
                Unit::End => return false,
                Unit::Constraint if self.named(next, name) => return true,
                _ => i = next,
            }
        }
    }

    /// The tokens of the constraint called `name`, or of column
    /// `col`'s NOT NULL. `Err`: it may not be dropped.
    fn find(
        &self,
        name: Option<&[u8]>,
        col: usize,
    ) -> core::result::Result<Option<(usize, usize)>, ()> {
        let mut i = self.body();
        let mut item = 0;
        loop {
            let start = i;
            let (u, next) = self.unit(i);
            i = next;
            match u {
                Unit::Constraint if name.is_some() || item == col => {
                    let hit = name.is_some_and(|n| self.named(i, n));
                    i = self.unit(i).1;
                    let (kind, next) = self.unit(i);
                    let bare = matches!(
                        kind,
                        Unit::Constraint | Unit::Clause | Unit::Comma | Unit::Close
                    );
                    if !bare {
                        i = self.constraint_end(next, kind);
                    }
                    if hit && matches!(kind, Unit::Key | Unit::Other | Unit::End) {
                        return Err(());
                    }
                    if hit || (name.is_none() && kind == Unit::Not) {
                        return Ok(Some((start, i)));
                    }
                }
                Unit::Not if name.is_none() && item == col => {
                    return Ok(Some((start, self.constraint_end(i, Unit::Other))));
                }
                Unit::Close | Unit::End => return Ok(None),
                Unit::Comma => item += 1,
                _ => {}
            }
        }
    }

    /// The text without tokens `from..to`.
    fn without(&self, from: usize, to: usize) -> AVec<u8> {
        let mut at = self.end(from.saturating_sub(1));
        let last = is_tok(self.toks, to, Tok::RParen) || is_tok(self.toks, to, Tok::Comma);
        if last && self.sql.get(..at).is_some_and(|s| s.ends_with(b",")) {
            at -= 1;
        }
        let mut out = copy_vec(self.sql.get(..at).unwrap_or_default());
        if !last {
            out.push(b' ');
        }
        out.extend_from_slice(self.sql.get(self.offset(to)..).unwrap_or_default());
        out
    }

    /// The text with `text` added at the end of column `col`'s
    /// definition (`None`: of the table's).
    fn with(&self, text: &[u8], col: Option<usize>) -> AVec<u8> {
        let mut i = self.body();
        let mut item = 0;
        loop {
            let (u, next) = self.unit(i);
            match u {
                Unit::Comma if col == Some(item) => break,
                Unit::Comma => item += 1,
                Unit::Close | Unit::End => break,
                _ => {}
            }
            i = next;
        }
        let at = self.offset(i);
        let mut out = copy_vec(self.sql.get(..at).unwrap_or_default());
        if col.is_none() {
            out.push(b',');
        }
        out.push(b' ');
        out.extend_from_slice(text);
        out.extend_from_slice(self.sql.get(at..).unwrap_or_default());
        out
    }
}

impl<S: Storage> Connection<S> {
    /// Plan ALTER TABLE ... ADD / DROP a constraint: the checks the pin
    /// makes when it prepares the statement.
    pub(in crate::session) fn plan_constraint(
        &self,
        arena: &Arena,
        table: ABytes,
        op: &ConstraintOp,
    ) -> Result<Plan, S::Error> {
        let name = handle_bytes(arena, table);
        let ca = &self.catalog_arena;
        let system = |n: &[u8]| {
            named(
                arena,
                SchemaKind::SystemTable,
                &[b"table ", n, b" may not be altered"],
            )
        };
        let Some(t) = self.catalog.find(ca, name) else {
            return Err(if Catalog::is_schema_name(name) {
                system(if self.is_temp {
                    b"sqlite_temp_master"
                } else {
                    b"sqlite_master"
                })
            } else if self.catalog.find_view(ca, name).is_some() {
                named(
                    arena,
                    SchemaKind::IsView,
                    &[b"cannot edit constraints of view \"", name, b"\""],
                )
            } else {
                crate::error::named_q!(arena, UnknownTable, "no such table: ", self, table, name)
            });
        };
        let tname = handle_bytes(ca, t.name);
        if tname.get(..7).is_some_and(|p| eq_ci(p, b"sqlite_")) {
            return Err(system(tname));
        }
        let t = t.usable()?;
        let col_of = |c: ABytes| {
            let n = handle_bytes(arena, c);
            t.columns
                .iter()
                .position(|c| eq_ci(handle_bytes(ca, c.name), n))
                .ok_or_else(|| {
                    named::<S::Error>(arena, SchemaKind::UnknownColumn, &[b"no such column: ", n])
                })
        };
        let owned = |h: ABytes| copy_vec(handle_bytes(arena, h));
        let op = match *op {
            ConstraintOp::SetNotNull { column, text } => Cons::SetNotNull {
                col: col_of(column)?,
                name: owned(column),
                text: owned(text),
            },
            ConstraintOp::DropNotNull { column } => Cons::DropNotNull {
                col: col_of(column)?,
            },
            ConstraintOp::AddCheck { name, expr, text } => {
                self.check_resolves(arena, t, expr)?;
                Cons::AddCheck {
                    name: name.map(owned),
                    expr: owned(expr),
                    text: owned(text),
                }
            }
            ConstraintOp::Drop { name } => Cons::Drop { name: owned(name) },
        };
        Ok(Plan::Alter16 {
            table: copy_vec(tname),
            op: AlterOp::Constraint(op),
        })
    }

    /// The new CHECK `expr` must resolve as one of `t`'s.
    fn check_resolves(
        &self,
        arena: &Arena,
        t: &crate::schema::TableDef,
        expr: ABytes,
    ) -> Result<(), S::Error> {
        let ca = &self.catalog_arena;
        let Ast::CreateTable {
            columns,
            pk_columns,
            ..
        } = crate::sql::parse::<S::Error>(handle_bytes(ca, t.sql), arena, self.lim())?
        else {
            return Err(Error::Unsupported);
        };
        crate::rules::validate_def::<S::Error>(
            arena,
            self.lim(),
            handle_bytes(ca, t.name),
            columns.as_slice(),
            pk_columns.as_slice(),
            &[expr],
            t.strict,
            t.has_rowid(),
            false,
        )?;
        Ok(())
    }

    /// Whether table `t` has a row for which `test` is true.
    async fn has_row(&mut self, t: &[u8], test: &[&[u8]]) -> Result<bool, S::Error> {
        let mut sql = copy_vec(b"SELECT 1 FROM ");
        // (A TEMP table may have the name too. The other databases'
        // connections are their own `main`.)
        sql.extend_from_slice(b"main.");
        sql.extend_from_slice(quoted(t).as_slice());
        sql.extend_from_slice(b" WHERE ");
        for part in test {
            sql.extend_from_slice(part);
        }
        let Ok(text) = core::str::from_utf8(sql.as_slice()) else {
            return Err(Error::Unsupported);
        };
        let prep: Boxed<'_, Result<Statement<'_, S>, S::Error>> = Box::pin(self.prepare(text));
        let mut st = prep.await?;
        let step: Boxed<'_, Result<Step, S::Error>> = Box::pin(st.step());
        Ok(step.await? == Step::Row)
    }
}

impl<'c, S: Storage> Statement<'c, S> {
    /// Run `op` on table `tn`.
    pub(super) async fn exec_constraint(&mut self, tn: &[u8], op: &Cons) -> Result<(), S::Error> {
        let rows = super::schema_rows(self.conn).await?;
        let Some((at, sql)) = rows.iter().enumerate().find_map(|(i, r)| {
            let own = eq_ci(r.ty.as_slice(), b"table") && eq_ci(r.name.as_slice(), tn);
            Some((i, r.sql.as_ref().filter(|_| own)?))
        }) else {
            return Err(Error::Unsupported);
        };
        let arena = Arena::new(
            Scope::Statement,
            self.conn.cfg.stmt_init,
            self.conn.cfg.stmt_max,
        )
        .with_functions(&self.conn.env.notes);
        let toks = crate::sql::lexer::lex::<S::Error>(sql.as_slice(), &arena)?;
        let def = Def {
            sql: sql.as_slice(),
            toks: toks.as_slice(),
            arena: &arena,
        };
        if let Cons::AddCheck { name: Some(n), .. } = op
            && def.has(n.as_slice())
        {
            return Err(named(
                &self.arena,
                SchemaKind::DuplicateConstraint,
                &[b"constraint ", n.as_slice(), b" already exists"],
            ));
        }
        let broken = match op {
            Cons::SetNotNull { name, .. } => {
                let name = quoted(name.as_slice());
                self.conn
                    .has_row(tn, &[name.as_slice(), b" IS NULL"])
                    .await?
            }
            // (A `--` comment may end the expression.)
            Cons::AddCheck { expr, .. } => {
                self.conn
                    .has_row(tn, &[b"(", expr.as_slice(), b"\n) IS FALSE"])
                    .await?
            }
            _ => false,
        };
        if broken {
            return Err(super::err(SchemaKind::ConstraintFailed));
        }
        let not_null = |col: usize| match def.find(None, col) {
            Ok(Some((a, b))) => def.without(a, b),
            _ => copy_vec(def.sql),
        };
        let new = match op {
            Cons::DropNotNull { col } => not_null(*col),
            Cons::SetNotNull { col, text, .. } => {
                let bare = not_null(*col);
                let toks = crate::sql::lexer::lex::<S::Error>(bare.as_slice(), &arena)?;
                let def = Def {
                    sql: bare.as_slice(),
                    toks: toks.as_slice(),
                    arena: &arena,
                };
                def.with(text.as_slice(), Some(*col))
            }
            Cons::AddCheck { text, .. } => def.with(text.as_slice(), None),
            Cons::Drop { name } => {
                let n = name.as_slice();
                match def.find(Some(n), 0) {
                    Ok(Some((a, b))) => def.without(a, b),
                    Ok(None) => {
                        return Err(named(
                            &self.arena,
                            SchemaKind::UnknownConstraint,
                            &[b"no such constraint: ", n],
                        ));
                    }
                    Err(()) => {
                        return Err(named(
                            &self.arena,
                            SchemaKind::CannotDropConstraint,
                            &[b"constraint may not be dropped: ", n],
                        ));
                    }
                }
            }
        };
        // (The edited text may be no statement: `NOT DEFERRABLE` stays
        // when its foreign key goes.)
        crate::error::on_err!(
            crate::sql::parse::<S::Error>(new.as_slice(), &arena, self.conn.lim()),
            e => {
                if let (Some(key), Ok(new)) =
                    (crate::error::Key::of(e), core::str::from_utf8(new.as_slice()))
                {
                    let (t, why) = (crate::error::Nm(tn), e.message_in(new));
                    let text = format_args!("error in table {t} after drop constraint: {why}");
                    self.conn.env.notes.say(key, None, text);
                }
            }
        )?;
        let row = &rows.as_slice()[at];
        let mut changed = AVec::new();
        changed.push((at, row.name.clone(), row.tbl.clone(), Some(new)));
        write_rows(self.conn, rows.as_slice(), changed.as_slice(), None).await?;
        self.conn.rebuild_catalog().await?;
        if !self.conn.explicit_txn {
            auto_commit_all!(self.conn)?;
        }
        Ok(())
    }
}
