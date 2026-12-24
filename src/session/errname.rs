//! The pin's messages for failed constraints, object names included
//! (v0.17, #54, `sql`): `UNIQUE constraint failed: t.a, t.b`,
//! `UNIQUE constraint failed: index 'i'`, `NOT NULL constraint
//! failed: t.a`, `CHECK constraint failed: a>0`. Each builds the
//! error a write raises and notes its message for
//! `Connection::error_message` (`crate::error::named`).

use super::{Connection, Storage};
use crate::arena::{AVec, Arena};
use crate::error::{Error, SchemaKind};
use crate::schema::TableDef;
use crate::sql::handle_bytes;

/// `kind`, its message `head` followed by `parts`.
fn noted<E>(arena: &Arena, kind: SchemaKind, head: &[u8], parts: &[&[u8]]) -> Error<E> {
    let n = parts.iter().map(|p| p.len()).sum();
    let mut m: AVec<u8> = AVec::new();
    if m.try_reserve(n).is_err() {
        return Error::Schema { kind };
    }
    for p in parts {
        m.extend_from_slice(p);
    }
    crate::error::named(arena, kind, &[head, m.as_slice()])
}

impl<S: Storage> Connection<S> {
    /// The table whose B-tree is rooted at `root`.
    fn table_at(&self, root: u32) -> Option<&TableDef> {
        self.catalog.tables.iter().find(|t| t.root == root)
    }

    /// `kind` for a key that conflicts in the index rooted at
    /// `ix_root` (the pin's `sqlite3UniqueConstraint`): its table's
    /// columns as `t.a, t.b`, or `index 'i'` for an index on an
    /// expression. A WITHOUT ROWID table's key is its own tree.
    pub(super) fn unique_failed<E>(
        &self,
        arena: &Arena,
        ix_root: u32,
        kind: SchemaKind,
    ) -> Error<E> {
        let ca = &self.catalog_arena;
        let Some(ix) = self.catalog.indexes.iter().find(|i| i.root == ix_root) else {
            return Error::Schema { kind };
        };
        #[cfg(feature = "expr_index")]
        if ix
            .ext
            .as_ref()
            .is_some_and(|e| e.exprs.iter().any(Option::is_some))
        {
            return noted(
                arena,
                kind,
                b"UNIQUE constraint failed: ",
                &[b"index '", handle_bytes(ca, ix.name), b"'"],
            );
        }
        let Some(t) = self.catalog.find(ca, handle_bytes(ca, ix.table)) else {
            return Error::Schema { kind };
        };
        let mut cols: AVec<Option<usize>> = AVec::new();
        for c in ix.columns.iter() {
            cols.push(c.col);
        }
        self.unique_cols(arena, kind, t, cols.as_slice())
    }

    /// `UniqueViolation` for a key that conflicts while `CREATE
    /// UNIQUE INDEX name` fills its index over the table rooted at
    /// `table_root` (key columns `cols`; `None` an expression).
    #[cfg(feature = "indexes")]
    pub(super) fn new_index_failed<E>(
        &self,
        arena: &Arena,
        table_root: u32,
        name: &[u8],
        cols: &[Option<usize>],
    ) -> Error<E> {
        let kind = SchemaKind::UniqueViolation;
        if cols.iter().any(Option::is_none) {
            return noted(
                arena,
                kind,
                b"UNIQUE constraint failed: ",
                &[b"index '", name, b"'"],
            );
        }
        match self.table_at(table_root) {
            Some(t) => self.unique_cols(arena, kind, t, cols),
            None => Error::Schema { kind },
        }
    }

    /// `UNIQUE constraint failed: t.a, t.b` over table `t`'s columns
    /// `cols`.
    fn unique_cols<E>(
        &self,
        arena: &Arena,
        kind: SchemaKind,
        t: &TableDef,
        cols: &[Option<usize>],
    ) -> Error<E> {
        let ca = &self.catalog_arena;
        let tn = handle_bytes(ca, t.name);
        let mut parts: AVec<&[u8]> = AVec::new();
        for (k, c) in cols.iter().enumerate() {
            if k > 0 {
                parts.push(b", ");
            }
            parts.push(tn);
            parts.push(b".");
            parts.push(match c.and_then(|i| t.columns.as_slice().get(i)) {
                Some(col) => handle_bytes(ca, col.name),
                None => b"rowid",
            });
        }
        noted(arena, kind, b"UNIQUE constraint failed: ", parts.as_slice())
    }

    /// `DuplicateRowid` for a rowid that conflicts in the table
    /// rooted at `root` (the pin's `sqlite3RowidConstraint`): its
    /// INTEGER PRIMARY KEY column, else `rowid`.
    pub(super) fn rowid_failed<E>(&self, arena: &Arena, root: u32) -> Error<E> {
        let kind = SchemaKind::DuplicateRowid;
        let ca = &self.catalog_arena;
        let Some(t) = self.table_at(root) else {
            return Error::Schema { kind };
        };
        let col: &[u8] = match t.rowid_alias.and_then(|i| t.columns.as_slice().get(i)) {
            Some(c) => handle_bytes(ca, c.name),
            None => b"rowid",
        };
        noted(
            arena,
            kind,
            b"UNIQUE constraint failed: ",
            &[handle_bytes(ca, t.name), b".", col],
        )
    }

    /// `NotNullViolation` for column `col` of the table rooted at
    /// `root`.
    pub(super) fn not_null_failed<E>(&self, arena: &Arena, root: u32, col: usize) -> Error<E> {
        let kind = SchemaKind::NotNullViolation;
        let ca = &self.catalog_arena;
        let Some(t) = self.table_at(root) else {
            return Error::Schema { kind };
        };
        let Some(c) = t.columns.as_slice().get(col) else {
            return Error::Schema { kind };
        };
        noted(
            arena,
            kind,
            b"NOT NULL constraint failed: ",
            &[handle_bytes(ca, t.name), b".", handle_bytes(ca, c.name)],
        )
    }
}

/// The column whose NULL failed a row `resolve_not_null` refused
/// (v0.17, #54): the first NULL in a NOT NULL column whose action
/// fails at once, else the first whose REPLACE found no default (the
/// pin's second pass). The columns before the failing one are
/// resolved by then, the ones after it untouched.
pub(super) fn not_null_column(
    row: &[crate::record::OwnedValue],
    not_null: &[bool],
    defaults: &[crate::record::OwnedValue],
    rowid_alias: Option<usize>,
    acts: &[crate::sql::ConflictAction],
    action: crate::sql::ConflictAction,
) -> Option<usize> {
    use crate::record::OwnedValue;
    use crate::sql::ConflictAction;
    let mut deferred = None;
    for (i, v) in row.iter().enumerate() {
        if !not_null.get(i).copied().unwrap_or(false)
            || Some(i) == rowid_alias
            || !matches!(v, OwnedValue::Null)
        {
            continue;
        }
        match acts.get(i).copied().unwrap_or(action) {
            ConflictAction::Replace => {
                if deferred.is_none() && matches!(defaults.get(i), Some(OwnedValue::Null) | None) {
                    deferred = Some(i);
                }
            }
            ConflictAction::Ignore => {}
            _ => return Some(i),
        }
    }
    deferred
}

/// What the pin's "CHECK constraint failed: X" names for each CHECK
/// of the table `sql` defines, in statement order (v0.17, #54): the
/// constraint's name, else its text trimmed. The name is the pin's
/// `constraintName`: the last `CONSTRAINT nm` seen, forgotten at the
/// start of each column definition and at the comma between two
/// table constraints (so `b CONSTRAINT x, CHECK(...)` is `x`). Empty
/// when the text does not lex.
pub(super) fn check_labels<E>(sql: &[u8], arena: &Arena) -> AVec<AVec<u8>> {
    use crate::sql::lexer::Tok;
    let mut out = AVec::new();
    let Ok(toks) = crate::sql::parser::tokens::<E>(sql, arena) else {
        return out;
    };
    let toks = toks.as_slice();
    let kw = |i: usize, w: &[u8]| {
        matches!(toks.get(i), Some(t) if matches!(t.tok, Tok::Ident(h, false)
            if handle_bytes(arena, h).eq_ignore_ascii_case(w)))
    };
    let Some(open) = toks.iter().position(|t| matches!(t.tok, Tok::LParen)) else {
        return out;
    };
    let mut name: Option<&[u8]> = None;
    let mut depth = 1usize;
    let mut seg_start = true;
    let mut prev_tcons = false;
    let mut i = open + 1;
    while i < toks.len() && depth > 0 {
        if depth == 1 && seg_start {
            seg_start = false;
            let tcons = [
                &b"CONSTRAINT"[..],
                b"PRIMARY",
                b"UNIQUE",
                b"CHECK",
                b"FOREIGN",
            ]
            .iter()
            .any(|w| kw(i, w));
            if !tcons || prev_tcons {
                name = None;
            }
            prev_tcons = tcons;
        }
        match toks[i].tok {
            Tok::LParen => depth += 1,
            Tok::RParen => depth -= 1,
            Tok::Comma if depth == 1 => seg_start = true,
            _ if depth == 1 && kw(i, b"CONSTRAINT") => match toks.get(i + 1).map(|t| &t.tok) {
                Some(Tok::Ident(h, _)) => {
                    name = Some(handle_bytes(arena, *h));
                    i += 1;
                }
                #[cfg(feature = "error_text")]
                Some(Tok::Text(h)) => {
                    name = Some(handle_bytes(arena, *h));
                    i += 1;
                }
                _ => {}
            },
            _ if depth == 1
                && kw(i, b"CHECK")
                && matches!(toks.get(i + 1).map(|t| &t.tok), Some(Tok::LParen)) =>
            {
                // The matching `)`.
                let mut d = 0usize;
                let mut j = i + 1;
                while let Some(t) = toks.get(j) {
                    match t.tok {
                        Tok::LParen => d += 1,
                        Tok::RParen => {
                            d -= 1;
                            if d == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    j += 1;
                }
                let (Some(a), Some(b)) = (toks.get(i + 1), toks.get(j)) else {
                    return AVec::new();
                };
                let label = match name {
                    Some(n) => n,
                    None => sql.get(a.offset + 1..b.offset).unwrap_or(&[]).trim_ascii(),
                };
                let mut l = AVec::new();
                if l.try_reserve(label.len()).is_err() {
                    return AVec::new();
                }
                #[cfg(feature = "error_text")]
                if name.is_none() {
                    push_dequoted(&mut l, label);
                } else {
                    l.extend_from_slice(label);
                }
                #[cfg(not(feature = "error_text"))]
                l.extend_from_slice(label);
                out.push(l);
                i = j;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// Append `text` as the pin names a CHECK by it (`sqlite3Dequote`): one
/// that starts with a quoted token is that token's value (`"a"<>7` is
/// `a`).
#[cfg(feature = "error_text")]
fn push_dequoted(out: &mut AVec<u8>, text: &[u8]) {
    let (body, close) = crate::record::dequote_q(text);
    let mut twice = false;
    for &c in body {
        twice = close != 0 && c == close && !twice;
        if !twice {
            out.push(c);
        }
    }
}
