//! `PRAGMA trusted_schema` (leaf `pragma_settings`, v0.17, #55): what a
//! schema object may use.
//!
//! The pin marks each function and virtual table innocuous, normal or
//! direct-only. An object stored in the schema (a view, a trigger, a
//! CHECK, a DEFAULT) may always use an innocuous one, a normal one only
//! while `trusted_schema` is on, and a direct-only one never. TEMP
//! objects are the connection's own, so they may use anything
//! (`sqlite3FixInit` marks no TEMP DDL).
//!
//! The view expander asks here for every FROM name and call it walks in
//! such an object (`cte::Expander`). CREATE TABLE and the writes ask for
//! the CHECK and DEFAULT texts, which no expander sees. A generated
//! column or index key cannot name one of these built-in functions at
//! all: they are non-deterministic. An application's function is checked
//! where its call is resolved (`query::user_fn`), whatever holds it.

use super::settings::Flag;
use super::*;
use crate::error::{SchemaKind, named};
use crate::sql::ast::Expr;
use crate::vtab::{Module, Vtab};

/// The built-in functions the pin does not mark innocuous
/// (`PRAGMA function_list`, flag 0x200000 clear) that hipp has.
const NOT_INNOCUOUS: [&[u8]; 11] = [
    b"bm25",
    b"highlight",
    b"match",
    b"median",
    b"percentile",
    b"percentile_cont",
    b"percentile_disc",
    b"rtreecheck",
    b"rtreedepth",
    b"rtreenode",
    b"snippet",
];

/// Refuse a call of the built-in function `name` with `n` arguments
/// from an untrusted schema. (An application's function goes by its own
/// flags, where the call is resolved: `query::user_fn`.)
pub(super) fn function<E>(arena: &Arena, name: &[u8], n: usize) -> Result<(), E> {
    #[cfg(feature = "functions")]
    if arena
        .functions()
        .is_some_and(|notes| notes.functions.find(name, n) != crate::function::Found::No)
    {
        return Ok(());
    }
    #[cfg(not(feature = "functions"))]
    let _ = n;
    if !NOT_INNOCUOUS.iter().any(|f| eq_ci(f, name)) {
        return Ok(());
    }
    Err(named(
        arena,
        SchemaKind::UnsafeFunction,
        &[b"unsafe use of ", name, b"()"],
    ))
}

/// Refuse a schema object that reads `name`, not a table or view of
/// `catalog`, when it is a virtual table riskier than `trusted` allows
/// (the pin's `eVtabRisk > trusted`).
pub(super) fn table<E>(
    arena: &Arena,
    catalog: &crate::schema::Catalog,
    ca: &Arena,
    name: &[u8],
    trusted: bool,
) -> Result<(), E> {
    let module = match catalog.find_vtab(ca, name) {
        Some(v) => v.tab.as_ref().ok().map(|t| t.module),
        None if catalog.find_readable(ca, name).is_some()
            || catalog.find_view(ca, name).is_some() =>
        {
            None
        }
        None => {
            let m = Module::lookup(name).filter(|m| m.eponymous());
            #[cfg(feature = "pragma_tables")]
            let m = m.or_else(|| super::pragma::tvf_tab(name).map(|t| t.module));
            m
        }
    };
    let refused = match module {
        // (Direct-only: it reads the file's raw pages.)
        Some(Module::Dbstat) => true,
        #[cfg(feature = "fts5")]
        Some(Module::Fts5Vocab) => !trusted,
        Some(Module::Pragma { .. }) => !trusted,
        #[cfg(feature = "pragma_tables")]
        Some(Module::PragFn) => !trusted,
        _ => false,
    };
    if !refused {
        return Ok(());
    }
    Err(named(
        arena,
        SchemaKind::UnsafeVirtualTable,
        &[b"unsafe use of virtual table \"", name, b"\""],
    ))
}

impl<S: Storage> Connection<S> {
    /// Whether the schema may use functions and virtual tables that are
    /// not known to be innocuous: `PRAGMA trusted_schema` without a
    /// statement (SQLite's `SQLITE_DBCONFIG_TRUSTED_SCHEMA`). On by
    /// default, as in SQLite's library. Turn it off before reading a
    /// file from an untrusted source.
    pub fn set_trusted_schema(&mut self, on: bool) {
        self.set_flag(Flag::TrustedSchema, on);
    }

    /// Whether ALTER TABLE is reading a view or trigger to edit it,
    /// where any function may stand (`Notes::allow_any`).
    pub(super) fn any_fn_allowed(&self) -> bool {
        self.env.notes.any_allowed()
    }

    /// Refuse a stored CHECK or DEFAULT whose `text` calls a function
    /// the schema is not trusted with.
    pub(super) fn trust_text(&self, arena: &Arena, text: &[u8]) -> Result<(), S::Error> {
        if self.is_temp || self.setting(Flag::TrustedSchema) {
            return Ok(());
        }
        let e = crate::sql::parser::parse_expr_text::<S::Error>(text, arena, self.lim())?;
        let mut r = Ok(());
        crate::rules::expr_any(&e, &mut |x| {
            if let Expr::Func { name, args, .. } = x {
                r = function(arena, handle_bytes(arena, *name), args.len());
            }
            r.is_err()
        });
        r
    }
}
