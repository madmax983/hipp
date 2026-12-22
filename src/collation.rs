//! Application-defined collating sequences (issue #67, `functions`;
//! ADR 0011): what `Connection::create_collation` registers.
//!
//! A [`Coll`](crate::record::Coll) is a small `Copy` value that every
//! key, comparison and sort in the engine carries, down to the B-tree.
//! So an application's collation is a reference to a [`Slot`] that lives
//! for the rest of the program: the slot (a name and a cell) is leaked,
//! while the comparison function in it is dropped when the collation is
//! replaced or removed or its connection closes. With `std` an emptied
//! slot is used again by the next collation of its name on the thread, so
//! what leaks is bounded by the number of names; without `std` each
//! registration on a new connection leaks one slot.

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::cmp::Ordering;

use crate::error::SchemaKind;
use crate::sql::eq_ci;

type Compare = dyn Fn(&[u8], &[u8]) -> Ordering;

struct Slot {
    name: Box<[u8]>,
    compare: RefCell<Option<Rc<Compare>>>,
}

#[cfg(feature = "std")]
std::thread_local! {
    /// The emptied slots of this thread's closed connections.
    static FREE: RefCell<Vec<&'static Slot>> = const { RefCell::new(Vec::new()) };
}

/// A slot named `name` that no connection uses.
fn take(name: &[u8]) -> &'static Slot {
    #[cfg(feature = "std")]
    if let Ok(Some(s)) = FREE.try_with(|f| {
        let mut f = f.try_borrow_mut().ok()?;
        let at = f.iter().position(|s| *s.name == *name)?;
        Some(f.swap_remove(at))
    }) {
        return s;
    }
    Box::leak(Box::new(Slot {
        name: name.into(),
        compare: RefCell::new(None),
    }))
}

/// A collating sequence the application defined.
#[derive(Clone, Copy)]
pub struct UserColl(&'static Slot);

impl PartialEq for UserColl {
    fn eq(&self, o: &Self) -> bool {
        core::ptr::eq(self.0, o.0)
    }
}

impl Eq for UserColl {}

impl core::fmt::Debug for UserColl {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "UserColl({})", self.0.name.escape_ascii())
    }
}

impl UserColl {
    /// The name it was registered under.
    pub(crate) fn name(self) -> &'static [u8] {
        &self.0.name
    }

    /// How two strings (UTF-8) compare. (No plan or catalog outlives
    /// its collations, so the slot is never empty here; an empty one
    /// compares as BINARY.)
    pub(crate) fn compare(self, a: &[u8], b: &[u8]) -> Ordering {
        let f = self.0.compare.try_borrow().ok().and_then(|f| f.clone());
        f.map_or_else(|| a.cmp(b), |f| f(a, b))
    }
}

/// A connection's application-defined collations.
#[derive(Default)]
pub(crate) struct Collations(RefCell<Inner>);

#[derive(Default)]
struct Inner {
    defs: Vec<UserColl>,
    /// Counts the changes: a catalog built before the last one is out
    /// of date (`Connection::colls_seen`).
    changes: u32,
}

impl Collations {
    /// Define `name` as `compare`, or remove it (`None`).
    pub(crate) fn set(&self, name: &str, compare: Option<Rc<Compare>>) -> Result<(), SchemaKind> {
        // (BINARY is what the engine itself compares with.)
        if name.eq_ignore_ascii_case("BINARY") {
            return Err(SchemaKind::FunctionDefinition);
        }
        let mut i = self
            .0
            .try_borrow_mut()
            .map_err(|_| SchemaKind::FunctionDefinition)?;
        if let Some(at) = i.defs.iter().position(|d| eq_ci(d.name(), name.as_bytes())) {
            free(i.defs.swap_remove(at));
        } else if compare.is_none() {
            return Ok(());
        }
        if let Some(f) = compare {
            let s = take(name.as_bytes());
            s.compare.replace(Some(f));
            i.defs.push(UserColl(s));
        }
        i.changes = i.changes.wrapping_add(1);
        Ok(())
    }

    /// The application's collation `name`.
    pub(crate) fn find(&self, name: &[u8]) -> Option<UserColl> {
        let i = self.0.try_borrow().ok()?;
        i.defs.iter().copied().find(|d| eq_ci(d.name(), name))
    }

    /// Their names, in the order they were defined.
    pub(crate) fn names(&self) -> Vec<&'static [u8]> {
        self.0.try_borrow().map_or_else(
            |_| Vec::new(),
            |i| i.defs.iter().map(|d| d.name()).collect(),
        )
    }

    /// How many times they changed.
    pub(crate) fn changes(&self) -> u32 {
        self.0.try_borrow().map_or(0, |i| i.changes)
    }
}

/// Drop `c`'s function; its slot may be used again.
fn free(c: UserColl) {
    let old = c.0.compare.take();
    #[cfg(feature = "std")]
    let _ = FREE.try_with(|f| {
        if let Ok(mut f) = f.try_borrow_mut() {
            f.push(c.0);
        }
    });
    // (Last: dropping it may run the application's code.)
    drop(old);
}

impl Drop for Collations {
    fn drop(&mut self) {
        for d in core::mem::take(&mut self.0.get_mut().defs) {
            free(d);
        }
    }
}
