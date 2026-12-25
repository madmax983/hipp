//! Parenthesised joins in a FROM clause (v0.17, `nested_from`):
//! `FROM a LEFT JOIN (b JOIN c USING (id)) ON ...`.
//!
//! The pin reads a parenthesised list of two or more sources as a FROM
//! subquery, `SELECT * FROM b JOIN c USING (id)`, flagged
//! `SF_NestedFrom`. What sets it apart from a written subquery is its
//! names: `b.x` and a bare `x` still reach the sources inside, whatever
//! alias the parentheses carry, and `*` shows what it would without
//! them. So its `*` (`SelectItem::Nested`) expands to more than a plain
//! one, every column tagged with where it came from (`Nest`):
//!
//! - for a source whose right neighbour joins with USING, first the
//!   joined value of each USING column, which a bare name finds;
//! - each source's own columns, the USING ones included;
//! - each table's rowid.
//!
//! `query::group_column` looks a name up among the tags before the
//! subquery's own column names, as the pin's `lookupName` does.

use crate::arena::AVec;
use crate::error::{Error, SchemaKind};
use crate::query::{RExpr, ScopeGroup, group_column, is_rowid_name, own_column};
use crate::sql::parser::eq_ci;

/// What a parenthesised join's column stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NestKind {
    /// A source's column.
    Column,
    /// A source's rowid, which no `*` shows.
    Rowid,
    /// The joined value of a USING column (the pin's `bUsingTerm`).
    Using,
}

/// Where a parenthesised join's column came from (the pin's
/// `ENAME_TAB` / `ENAME_ROWID` names, `schema.table.column`).
#[derive(Debug, Clone)]
pub struct Nest {
    /// The source's alias or table name; empty for a USING column.
    pub table: AVec<u8>,
    /// The source's database (`SourceDesc::db`).
    pub db: u8,
    /// The column's name inside the parentheses.
    pub name: AVec<u8>,
    pub kind: NestKind,
    /// An unqualified `*` leaves it out (`COLFLAG_NOEXPAND`): a USING
    /// column of one side.
    pub quiet: bool,
}

impl Nest {
    /// Whether `[db.][table.]name` names this column (the pin's
    /// `sqlite3MatchEName`).
    pub fn matches(&self, table: Option<&[u8]>, name: &[u8], db: u8) -> bool {
        (db == 0 || self.db == db)
            && table.is_none_or(|t| eq_ci(self.table.as_slice(), t))
            && if self.kind == NestKind::Rowid {
                is_rowid_name(name)
            } else {
                eq_ci(self.name.as_slice(), name)
            }
    }

    /// Whether `*` (`table` None) or `table.*` shows this column.
    pub fn shown(&self, table: Option<&[u8]>) -> bool {
        self.kind != NestKind::Rowid
            && match table {
                Some(t) => eq_ci(self.table.as_slice(), t),
                None => !self.quiet,
            }
    }
}

/// Mark the columns `*` leaves out because a USING column of the same
/// name comes before them, and make every name unique, as the pin's
/// `sqlite3ColumnsFromExprList` does in one pass. (From the fifth
/// repeat on the pin's suffix is random; here it counts on.)
pub fn settle(names: &mut [AVec<u8>], nest: &mut [Nest]) {
    for i in 0..names.len() {
        let (done, rest) = names.split_at_mut(i);
        let Some(name) = rest.first_mut() else {
            return;
        };
        let taken = |n: &[u8]| done.iter().position(|d| eq_ci(d.as_slice(), n));
        let mut cnt = 0i64;
        while let Some(at) = taken(name.as_slice()) {
            if cnt <= 4
                && nest.get(at).is_some_and(|n| n.kind == NestKind::Using)
                && let Some(n) = nest.get_mut(i)
            {
                n.quiet = true;
            }
            cnt += 1;
            let mut next = AVec::new();
            next.extend_from_slice(crate::rules::name_stem(name.as_slice()));
            next.push(b':');
            crate::record::render_int(cnt, &mut next);
            *name = next;
        }
    }
}

/// The rowid name a table's columns leave free (the pin's
/// `sqlite3RowidAlias`).
pub fn rowid_alias(mut has: impl FnMut(&[u8]) -> bool) -> Option<&'static [u8]> {
    [&b"_ROWID_"[..], b"ROWID", b"OID"]
        .into_iter()
        .find(|n| !has(n))
}

/// Expand a parenthesised join's `*` over its sources: the items with
/// their names, and what each stands for.
pub fn expand<E>(
    cur: &ScopeGroup,
    out: &mut AVec<(RExpr, AVec<u8>)>,
    #[cfg(feature = "error_text")] arena: &crate::arena::Arena,
) -> Result<AVec<Nest>, Error<E>> {
    let srcs = cur.sources.as_slice();
    let mut nest: AVec<Nest> = AVec::new();
    let mut names: AVec<AVec<u8>> = AVec::new();
    let mut items: AVec<RExpr> = AVec::new();
    let unknown = || Error::Schema {
        kind: SchemaKind::UnknownColumn,
    };
    for (si, src) in srcs.iter().enumerate() {
        let next = srcs.get(si + 1);
        for u in next.iter().flat_map(|n| n.using.iter()) {
            items.push(group_column::<E>(cur, None, u.as_slice(), 0).ok_or_else(unknown)??);
            names.push(u.clone());
            nest.push(Nest {
                table: AVec::new(),
                db: 0,
                name: u.clone(),
                kind: NestKind::Using,
                quiet: false,
            });
        }
        for (ci, (cname, _)) in src.columns.iter().enumerate() {
            let n = cname.as_slice();
            let inner = src.nest.as_slice().get(ci);
            if src.is_hidden(ci) || inner.is_some_and(|c| c.kind == NestKind::Rowid) {
                continue;
            }
            let e = own_column::<E>(
                cur,
                si,
                ci,
                true,
                #[cfg(feature = "error_text")]
                (arena, None),
            )?;
            let joined = src.uses(n) || next.is_some_and(|s| s.uses(n));
            nest.push(match inner {
                Some(c) => Nest {
                    kind: NestKind::Column,
                    quiet: c.quiet || joined,
                    ..c.clone()
                },
                None => Nest {
                    table: src.table_name(),
                    db: src.db,
                    name: cname.clone(),
                    kind: NestKind::Column,
                    quiet: joined,
                },
            });
            items.push(e);
            names.push(cname.clone());
        }
        if src.has_rowid
            && let Some(n) = rowid_alias(|n| src.column_index(n).is_some())
        {
            let own = Some(src.qualifier.as_slice()).filter(|q| !q.is_empty());
            let rowid = match own.and_then(|_| group_column::<E>(cur, own, n, src.db)) {
                Some(r) => r?,
                None => RExpr::Rowid(cur.first_src + si),
            };
            let mut name = AVec::new();
            name.extend_from_slice(n);
            items.push(rowid);
            names.push(name.clone());
            nest.push(Nest {
                table: src.table_name(),
                db: src.db,
                name,
                kind: NestKind::Rowid,
                quiet: false,
            });
        }
    }
    settle(names.as_mut_slice(), nest.as_mut_slice());
    for (e, n) in items.iter().zip(names.iter()) {
        out.push((e.clone(), n.clone()));
    }
    Ok(nest)
}
