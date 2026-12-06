//! A connection's last error, in full (v0.17, #54, `sql`).
//!
//! An [`Error`] stays a string-free value (SPEC §5.8), so where the
//! pin's message names an object (`no such table: t`, `UNIQUE
//! constraint failed: t.a`) the name travels beside it: the site that
//! raises the error records the whole message here, through the
//! statement's arena (`Arena::note`, `error::named`), and the
//! connection keeps what its last `prepare` / `step` failed with.
//! `Connection::error_message` reads it back the way the pin's
//! `sqlite3_errmsg()` does. A note is only used for an error of the
//! kind it was recorded for, so an error raised where no name was
//! recorded reads as its plain message (`no such table`), never as
//! another object's.

use alloc::string::String;
use core::cell::RefCell;
use core::fmt::Write as _;

use super::{Error, SchemaKind};
use crate::arena::AVec;

/// The notes one connection (and its TEMP and attached databases)
/// share.
#[derive(Default)]
pub(crate) struct Notes(RefCell<Inner>);

#[derive(Default)]
struct Inner {
    /// The last named error raised in the current call: its kind and
    /// full message.
    note: Option<(SchemaKind, AVec<u8>)>,
    /// What the last call failed with (`None`: it succeeded).
    last: Option<Error<()>>,
    /// That call's SQL text (a parse error's message quotes it).
    sql: AVec<u8>,
}

/// `parts`, concatenated, or `None` when the allocator refuses.
fn joined(parts: &[&[u8]]) -> Option<AVec<u8>> {
    let n = parts.iter().map(|p| p.len()).sum();
    let mut v = AVec::new();
    v.try_reserve(n).ok()?;
    for p in parts {
        v.extend_from_slice(p);
    }
    Some(v)
}

impl Notes {
    /// Record the full message of the `kind` error being raised.
    pub(crate) fn note(&self, kind: SchemaKind, parts: &[&[u8]]) {
        if let Ok(mut i) = self.0.try_borrow_mut() {
            i.note = joined(parts).map(|m| (kind, m));
        }
    }

    /// A call starts: forget the last one.
    #[inline]
    pub(crate) fn begin(&self) {
        if let Ok(mut i) = self.0.try_borrow_mut()
            && (i.note.is_some() || i.last.is_some())
        {
            i.note = None;
            i.last = None;
        }
    }

    /// The call failed with `e`; `sql` is its statement text.
    pub(crate) fn fail<E>(&self, e: &Error<E>, sql: &[u8]) {
        if let Ok(mut i) = self.0.try_borrow_mut() {
            i.last = Some(e.unit_copy());
            i.sql.clear();
            if i.sql.try_reserve(sql.len()).is_ok() {
                i.sql.extend_from_slice(sql);
            }
        }
    }

    /// The pin's `sqlite3_errmsg()` for the last call: its error's
    /// full message, or `not an error`.
    pub(crate) fn message(&self) -> String {
        let mut s = String::new();
        let Ok(i) = self.0.try_borrow() else {
            return s;
        };
        let Some(e) = &i.last else {
            s.push_str("not an error");
            return s;
        };
        if let (Error::Schema { kind }, Some((k, m))) = (e, &i.note)
            && kind == k
        {
            if s.try_reserve(m.len()).is_ok() {
                s.push_str(core::str::from_utf8(m.as_slice()).unwrap_or(e.message()));
            }
            return s;
        }
        let sql = core::str::from_utf8(i.sql.as_slice()).unwrap_or("");
        // (A parse error quotes at most one token of the text.)
        if s.try_reserve(sql.len() + 64).is_ok() {
            let _ = write!(s, "{}", e.message_in(sql));
        }
        s
    }
}

impl core::fmt::Debug for Notes {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Notes")
    }
}
