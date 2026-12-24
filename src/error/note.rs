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
pub(crate) struct Notes {
    inner: RefCell<Inner>,
    /// The application-defined functions, which those databases share
    /// the same way.
    #[cfg(feature = "functions")]
    pub(crate) functions: crate::function::Registry,
    /// The application-defined collations, likewise.
    #[cfg(feature = "functions")]
    pub(crate) collations: crate::collation::Collations,
    /// `PRAGMA trusted_schema` is off: the schema may call only the
    /// functions registered `INNOCUOUS`.
    #[cfg(all(feature = "functions", feature = "pragma_settings"))]
    pub(crate) untrusted: core::cell::Cell<bool>,
    /// ALTER TABLE is resolving a view or trigger to edit its text,
    /// where any function may stand (the pin's `IN_RENAME_OBJECT`).
    #[cfg(any(feature = "functions", feature = "pragma_settings"))]
    any_fn: core::cell::Cell<bool>,
}

/// What `Notes::set_base` and `Notes::set_temp` say of the text being
/// prepared.
#[cfg(feature = "pragma_tables")]
#[derive(Clone, Copy, Default)]
pub(crate) struct Place {
    base: (usize, usize),
    #[cfg(feature = "functions")]
    temp: bool,
    #[cfg(feature = "functions")]
    own: (usize, usize),
}

#[derive(Default)]
struct Inner {
    /// The last named error raised in the current call: its kind,
    /// full message, and the byte offset of the name in the prepared
    /// SQL where the pin reports one (`sqlite3_error_offset`).
    note: Option<(SchemaKind, AVec<u8>, Option<usize>)>,
    /// The address range of the SQL text `prepare` is planning (the
    /// statement arena's copy), whose names are handles into it:
    /// `note_at` turns a name's address into its offset.
    base: (usize, usize),
    /// That text runs on the TEMP database, whose objects the
    /// application made itself (`Notes::in_schema`).
    #[cfg(feature = "functions")]
    temp: bool,
    /// The address range of that text with TEMP views written in, when
    /// it reads any (`temp::Route::MainAs`): they are the
    /// application's own too.
    #[cfg(feature = "functions")]
    own: (usize, usize),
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

/// `Notes::allow_any`, until dropped.
#[cfg(any(feature = "functions", feature = "pragma_settings"))]
pub(crate) struct AnyFn(alloc::rc::Rc<Notes>);

#[cfg(any(feature = "functions", feature = "pragma_settings"))]
impl Drop for AnyFn {
    fn drop(&mut self) {
        self.0.any_fn.set(false);
    }
}

impl Notes {
    /// Record the full message of the `kind` error being raised.
    pub(crate) fn note(&self, kind: SchemaKind, parts: &[&[u8]]) {
        if let Ok(mut i) = self.inner.try_borrow_mut() {
            i.note = joined(parts).map(|m| (kind, m, None));
        }
    }

    /// `note`, for an error the pin places at `name` (its
    /// `sqlite3RecordErrorOffsetOfExpr`): when `name` lies in the text
    /// being prepared, its offset there is kept too.
    pub(crate) fn note_at(&self, kind: SchemaKind, parts: &[&[u8]], name: &[u8]) {
        if let Ok(mut i) = self.inner.try_borrow_mut() {
            let (start, len) = i.base;
            let at = (name.as_ptr() as usize).wrapping_sub(start);
            let off = (len > 0 && at < len).then_some(at);
            i.note = joined(parts).map(|m| (kind, m, off));
        }
    }

    /// Reword the note of a call that resolved to no function, or to
    /// none for its argument count, as the pin's code generator does:
    /// `unknown function: f()`, at no offset (`error::stored`).
    #[cfg(feature = "functions")]
    pub(crate) fn unknown_function(&self, kind: SchemaKind) {
        let Ok(mut i) = self.inner.try_borrow_mut() else {
            return;
        };
        let Some((k, m, _)) = &i.note else { return };
        let name = match kind {
            SchemaKind::UnknownFunction => m.as_slice().strip_prefix(b"no such function: "),
            SchemaKind::WrongArgumentCount => m
                .as_slice()
                .strip_prefix(b"wrong number of arguments to function ")
                .and_then(|m| m.strip_suffix(b"()")),
            _ => None,
        };
        if let Some(name) = name.filter(|_| *k == kind) {
            let m = joined(&[b"unknown function: ", name, b"()"]);
            i.note = m.map(|m| (kind, m, None));
        }
    }

    /// `prepare` plans `sql` (the statement arena's copy): names in it
    /// get offsets (`note_at`).
    pub(crate) fn set_base(&self, sql: &[u8]) {
        if let Ok(mut i) = self.inner.try_borrow_mut() {
            i.base = (sql.as_ptr() as usize, sql.len());
        }
    }

    /// The text being prepared, for `set_place` once a statement
    /// nested in its run is done.
    #[cfg(feature = "pragma_tables")]
    pub(crate) fn place(&self) -> Place {
        self.inner.try_borrow().map_or_else(
            |_| Place::default(),
            |i| Place {
                base: i.base,
                #[cfg(feature = "functions")]
                temp: i.temp,
                #[cfg(feature = "functions")]
                own: i.own,
            },
        )
    }

    #[cfg(feature = "pragma_tables")]
    pub(crate) fn set_place(&self, p: Place) {
        if let Ok(mut i) = self.inner.try_borrow_mut() {
            i.base = p.base;
            #[cfg(feature = "functions")]
            {
                i.temp = p.temp;
                i.own = p.own;
            }
        }
    }

    /// Whether the text being prepared runs on the TEMP database
    /// (after `set_base`).
    #[cfg(feature = "functions")]
    pub(crate) fn set_temp(&self, temp: bool) {
        if let Ok(mut i) = self.inner.try_borrow_mut() {
            i.temp = temp;
        }
    }

    /// Main runs the statement as `text`, its TEMP views written in;
    /// empty when it reads none.
    #[cfg(feature = "functions")]
    pub(crate) fn set_own(&self, text: &[u8]) {
        if let Ok(mut i) = self.inner.try_borrow_mut() {
            i.own = (text.as_ptr() as usize, text.len());
        }
    }

    /// While the answer lives, a call in a stored view or trigger may
    /// be of any function: ALTER TABLE is editing its text.
    #[cfg(any(feature = "functions", feature = "pragma_settings"))]
    pub(crate) fn allow_any(self: &alloc::rc::Rc<Self>) -> AnyFn {
        self.any_fn.set(true);
        AnyFn(self.clone())
    }

    /// Whether `allow_any` holds.
    #[cfg(feature = "pragma_settings")]
    pub(crate) fn any_allowed(&self) -> bool {
        self.any_fn.get()
    }

    /// Whether `name`, a function name being resolved, was read from a
    /// database file's schema (the pin's `EP_FromDDL`): it is not part
    /// of the text being prepared, nor of a TEMP object's.
    #[cfg(feature = "functions")]
    pub(crate) fn in_schema(&self, name: &[u8]) -> bool {
        let out =
            |(start, len): (usize, usize)| (name.as_ptr() as usize).wrapping_sub(start) >= len;
        !self.any_fn.get()
            && self
                .inner
                .try_borrow()
                .map_or(true, |i| !i.temp && out(i.base) && out(i.own))
    }

    /// A call starts: forget the last one.
    #[inline]
    pub(crate) fn begin(&self) {
        if let Ok(mut i) = self.inner.try_borrow_mut()
            && (i.note.is_some() || i.last.is_some() || i.base.1 > 0)
        {
            i.note = None;
            i.last = None;
            i.base = (0, 0);
        }
    }

    /// The call failed with `e`; `sql` is its statement text.
    pub(crate) fn fail<E>(&self, e: &Error<E>, sql: &[u8]) {
        if let Ok(mut i) = self.inner.try_borrow_mut() {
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
        let Ok(i) = self.inner.try_borrow() else {
            return s;
        };
        let Some(e) = &i.last else {
            s.push_str("not an error");
            return s;
        };
        if let (Error::Schema { kind }, Some((k, m, _))) = (e, &i.note)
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

impl Notes {
    /// The pin's `sqlite3_error_offset()` for the last call, where hipp
    /// knows it: the byte offset of a named error's name in the
    /// prepared SQL, or of a parse error's token.
    pub(crate) fn offset(&self) -> Option<usize> {
        let i = self.inner.try_borrow().ok()?;
        match (&i.last, &i.note) {
            (Some(Error::Schema { kind }), Some((k, _, off))) if kind == k => *off,
            (Some(e), _) => e.error_offset(core::str::from_utf8(i.sql.as_slice()).ok()?),
            (None, _) => None,
        }
    }
}

impl core::fmt::Debug for Notes {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Notes")
    }
}
