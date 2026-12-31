//! Scoped bump arenas — hipp's allocation architecture (SPEC §7.5).
//!
//! This is the ONLY module in the crate permitted `unsafe` (the crate
//! root denies it; this module is the bounded exception — see SPEC §6).
//! It also hosts `AVec`, the growable collection type other modules use,
//! so that no code outside this module names an allocating type from
//! the global allocator directly (SPEC §7.5.1's load-bearing rule).
//!
//! An `Arena` is a chain of byte chunks behind a bump pointer:
//! - allocation is an alignment fix + an addition,
//! - chunks are never moved once allocated, so handed-out slices stay
//!   valid for the scope's life,
//! - reset is O(1) (watermarks move, chunks are retained),
//! - every allocation is checked against the scope's configured
//!   maximum and fails with `ArenaError` instead of aborting (R9).

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::cell::{Cell, UnsafeCell};
use core::marker::PhantomData;
use core::mem::{ManuallyDrop, needs_drop, size_of};
use core::ptr::NonNull;

use crate::error::{ArenaError, Scope};

/// Backing-store choice (SPEC §7.5.6). `Global` grows chunks from the
/// global allocator up to the arena's maximum. `Caller` carves the
/// scope's maximum out of one caller-lent slab at construction, so the
/// engine needs no global allocator at all.
pub enum ArenaBacking<'m> {
    Global,
    Caller(&'m mut [u8]),
}

struct Chunk {
    ptr: *mut u8,
    len: usize,
}

struct Inner {
    chunks: Vec<Chunk>,
    /// Owned chunk allocations, held as raw pointers from
    /// `Box::into_raw` and freed in `Drop` (borrowed caller slabs are
    /// chunks without an entry here). Raw ownership, not `Box`, is
    /// what keeps the chunk pointers valid: moving a `Box` asserts
    /// unique access and would invalidate every pointer previously
    /// derived from it (a Stacked Borrows violation miri reported
    /// when the box was pushed after its pointer was taken).
    owned: Vec<*mut [u8]>,
    /// Bytes consumed in each chunk (parallel to `chunks`).
    offs: Vec<usize>,
    /// Total retained capacity (sum of chunk capacities).
    capacity: usize,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for &raw in self.owned.iter() {
            // SAFETY: every entry came from `Box::into_raw` in
            // `alloc_pos`, is dropped exactly once (here), and no
            // slice handed out by the arena outlives the arena.
            drop(unsafe { Box::from_raw(raw) });
        }
    }
}

impl Inner {
    /// Shared view of `len` bytes at `start` in chunk `i` — only that
    /// range, never the whole chunk: a whole-chunk reference would
    /// overlap slices the arena has already handed out.
    fn range(&self, i: usize, start: usize, len: usize) -> &[u8] {
        let c = &self.chunks[i];
        assert!(
            start <= c.len && len <= c.len - start,
            "arena range in bounds"
        );
        // SAFETY: chunk pointers are valid for the arena's life and
        // never move (owned boxes are never reallocated after push;
        // caller slabs are contractually kept alive by the caller), and
        // the range is in bounds (checked above).
        unsafe { core::slice::from_raw_parts(c.ptr.add(start), len) }
    }
    /// Mutable view of a freshly bumped range of chunk `i`. Exactly the
    /// new range is borrowed, so it cannot alias any live slice the
    /// arena handed out earlier — including a caller copying arena
    /// bytes back into the same arena (`alloc_copy_handle` on an
    /// arena-resident source, which miri flagged when this borrowed
    /// the whole chunk).
    fn range_mut(&mut self, i: usize, start: usize, len: usize) -> &mut [u8] {
        let c = &self.chunks[i];
        assert!(
            start <= c.len && len <= c.len - start,
            "arena range in bounds"
        );
        // SAFETY: as for `range`; bump discipline guarantees the range
        // was never handed out before.
        unsafe { core::slice::from_raw_parts_mut(c.ptr.add(start), len) }
    }
}

/// A scoped bump arena. Interior-mutable: allocations take `&self` and
/// return slices borrowed for the arena borrow's lifetime, which is
/// what lets a parser build a tree of slices without threading `&mut`
/// through every layer. Not `Sync` — one scope, one thread of control,
/// matching the one-in-flight rule (SPEC §5.1.2).
pub struct Arena {
    inner: UnsafeCell<Inner>,
    /// Logical bytes consumed (sum of chunk offsets, padding included).
    used: Cell<usize>,
    high: Cell<usize>,
    max: usize,
    scope: Scope,
    /// Where an error raised over this arena records the object it
    /// names (v0.17, #54, `sql`; `crate::error::Notes`): the
    /// connection's last-error message. `None` for an arena of no
    /// connection's.
    #[cfg(feature = "sql")]
    notes: Option<alloc::rc::Rc<crate::error::Notes>>,
    /// The double-quoted names that name resolution read as strings
    /// (v0.17), while ALTER TABLE wants their places.
    #[cfg(feature = "sql")]
    strings: Cell<Option<AVec<ABytes>>>,
}

const ALIGN: usize = 8;

/// The size of the chunk `alloc_pos` adds for a `len`-byte allocation
/// after a last chunk of `last_cap` bytes (0: none yet), with
/// `capacity` bytes retained of the budget `max`; `None` when the
/// budget cannot hold it.
fn next_cap(last_cap: usize, capacity: usize, len: usize, max: usize) -> Option<usize> {
    // Geometric growth from the last chunk size.
    let mut new_cap = if last_cap == 0 {
        4096usize
    } else {
        last_cap.saturating_mul(2)
    };
    if new_cap < len + ALIGN {
        new_cap = len + ALIGN;
    }
    if capacity + new_cap > max {
        // The rest of the budget as one last chunk might still fit
        // where the geometric one did not (v0.17: a chunk of exactly
        // the need left every later allocation a chunk of its own,
        // each wasting its alignment, and a rewound arena could not
        // reuse them).
        new_cap = max.saturating_sub(capacity);
        if new_cap < len + ALIGN {
            return None;
        }
    }
    Some(new_cap)
}

impl Arena {
    /// Global-backed arena. Memory is retained lazily: the first chunk
    /// is allocated on first use, sized `initial` (clamped to `max`).
    pub fn new(scope: Scope, _initial: usize, max: usize) -> Arena {
        Arena {
            inner: UnsafeCell::new(Inner {
                chunks: Vec::new(),
                owned: Vec::new(),
                offs: Vec::new(),
                capacity: 0,
            }),
            used: Cell::new(0),
            high: Cell::new(0),
            max,
            scope,
            #[cfg(feature = "sql")]
            notes: None,
            #[cfg(feature = "sql")]
            strings: Cell::new(None),
        }
    }

    /// `name`, in double quotes, is a string.
    #[cfg(feature = "sql")]
    pub(crate) fn note_string(&self, name: ABytes) {
        if let Some(mut l) = self.strings.take() {
            l.push(name);
            self.strings.set(Some(l));
        }
    }

    /// The names `note_string` had since the last call. The first
    /// call starts the log.
    #[cfg(feature = "sql")]
    pub(crate) fn take_strings(&self) -> AVec<ABytes> {
        self.strings.replace(Some(AVec::new())).unwrap_or_default()
    }

    /// This arena, recording the names its errors carry in `notes`
    /// (v0.17, #54, `sql`).
    #[cfg(all(feature = "sql", any(feature = "triggers", feature = "foreign_keys")))]
    pub(crate) fn with_notes(mut self, notes: &alloc::rc::Rc<crate::error::Notes>) -> Arena {
        self.notes = Some(notes.clone());
        self
    }

    /// This arena, whose statement may call the application-defined
    /// functions kept with `notes` (`functions`; unchanged without it).
    #[cfg(feature = "sql")]
    #[inline(always)]
    #[cfg_attr(
        not(any(feature = "functions", feature = "error_text")),
        allow(unused_mut, unused_variables)
    )]
    pub(crate) fn with_functions(mut self, notes: &alloc::rc::Rc<crate::error::Notes>) -> Arena {
        #[cfg(any(feature = "functions", feature = "error_text"))]
        {
            self.notes = Some(notes.clone());
        }
        self
    }

    /// Record that the error of `kind` about to be returned reads, in
    /// full, as the concatenation of `parts` (v0.17, #54, `sql`;
    /// `crate::error::named`). Nothing when the arena has no notes.
    #[cfg(feature = "sql")]
    pub(crate) fn note(&self, kind: crate::error::SchemaKind, parts: &[&[u8]]) {
        if let Some(n) = &self.notes {
            n.note(kind, parts);
        }
    }

    /// The database name written before name `h` in the text being
    /// prepared (`main . t`), without its quotes.
    #[cfg(feature = "error_text")]
    pub(crate) fn qualifier(&self, h: ABytes) -> Option<&[u8]> {
        let quote = |b: u8| matches!(b, b'"' | b'`' | b'[' | b'\'');
        let n = self.slice_at(h.pos as usize, h.len as usize)?;
        let at = self.notes.as_ref()?.text_before(n)?;
        let t = self.slice_at((h.pos as usize).checked_sub(at)?, at)?;
        let t = match t.split_last() {
            Some((&q, r)) if quote(q) => r,
            _ => t,
        };
        let t = t.trim_ascii_end().strip_suffix(b".")?.trim_ascii_end();
        let (&last, body) = t.split_last()?;
        if quote(last) || last == b']' {
            let open = if last == b']' { b'[' } else { last };
            let from = body.iter().rposition(|b| *b == open)?;
            return body.get(from + 1..);
        }
        let word = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | 0x80..);
        let from = t.iter().rposition(|b| !word(b)).map_or(0, |i| i + 1);
        t.get(from..).filter(|w| !w.is_empty())
    }

    /// The `*` of `h.*`, in the text being prepared.
    #[cfg(feature = "error_text")]
    pub(crate) fn star_after(&self, h: ABytes) -> Option<&[u8]> {
        let at = (h.pos as usize).checked_add(h.len as usize)?;
        let notes = self.notes.as_ref()?;
        let from = notes.text_before(self.slice_at(h.pos as usize, h.len as usize)?)?;
        let left = notes.text_len().checked_sub(from + h.len as usize)?;
        let rest = self.slice_at(at, left)?;
        let star = rest.iter().position(|b| *b == b'*')?;
        rest.get(star..=star)
    }

    /// Whether the router cut a schema name before name `h`
    /// (`Notes::cut_before`).
    #[cfg(feature = "error_text")]
    pub(crate) fn cut_before(&self, h: ABytes) -> Option<bool> {
        let n = self.slice_at(h.pos as usize, h.len as usize)?;
        let notes = self.notes.as_ref()?;
        let at = notes.text_before(n)?;
        let text = self.slice_at((h.pos as usize).checked_sub(at)?, notes.text_len())?;
        notes.cut_before(text, at)
    }

    /// Whether `b` lies in this arena.
    #[cfg(feature = "error_text")]
    pub(crate) fn holds(&self, b: &[u8]) -> bool {
        self.handle_of(b).is_some()
    }

    /// The text being prepared, when name `h` lies in it.
    #[cfg(all(feature = "error_text", feature = "triggers"))]
    pub(crate) fn text_of(&self, h: ABytes) -> Option<ABytes> {
        let notes = self.notes.as_ref()?;
        let at = notes.text_before(self.slice_at(h.pos as usize, h.len as usize)?)?;
        Some(ABytes {
            pos: h.pos.checked_sub(u32::try_from(at).ok()?)?,
            len: u32::try_from(notes.text_len()).ok()?,
        })
    }

    /// Whether name `h` is double-quoted in the text being prepared.
    #[cfg(feature = "error_text")]
    pub(crate) fn quoted(&self, h: ABytes) -> bool {
        let at = self
            .slice_at(h.pos as usize, h.len as usize)
            .zip(self.notes.as_ref())
            .and_then(|(n, notes)| notes.text_before(n));
        at.is_some_and(|at| {
            at > 0 && self.slice_at((h.pos as usize).wrapping_sub(1), 1) == Some(b"\"")
        })
    }

    /// Name `h` as the text being prepared spells it: with its quotes.
    #[cfg(feature = "error_text")]
    pub(crate) fn written(&self, h: ABytes) -> &[u8] {
        let n = self
            .slice_at(h.pos as usize, h.len as usize)
            .unwrap_or_default();
        let around = self
            .notes
            .as_ref()
            .and_then(|notes| notes.text_before(n))
            .filter(|at| *at > 0)
            .and_then(|_| self.slice_at(h.pos as usize - 1, h.len as usize + 2));
        match around {
            Some(
                w @ ([b'"', .., b'"'] | [b'`', .., b'`'] | [b'[', .., b']'] | [b'\'', .., b'\'']),
            ) => w,
            _ => n,
        }
    }

    /// `crate::error::Notes::say` in this arena's notes.
    #[cfg(feature = "error_text")]
    pub(crate) fn say(
        &self,
        key: crate::error::Key,
        at: Option<&[u8]>,
        text: core::fmt::Arguments<'_>,
    ) {
        if let Some(n) = &self.notes {
            n.say(key, at, text);
        }
    }

    /// The application-defined functions this arena's statement may
    /// call, with the notes their calls are checked against.
    #[cfg(feature = "functions")]
    pub(crate) fn functions(&self) -> Option<&crate::error::Notes> {
        self.notes.as_deref()
    }

    /// `note`, placed at `name` (its offset in the SQL being prepared:
    /// `crate::error::Notes::note_at`).
    #[cfg(feature = "sql")]
    pub(crate) fn note_at(&self, kind: crate::error::SchemaKind, parts: &[&[u8]], name: &[u8]) {
        if let Some(n) = &self.notes {
            n.note_at(kind, parts, name);
        }
    }

    /// Caller-backed arena (SPEC §7.5.6): the whole scope lives inside
    /// one lent slab; `max` becomes the slab length and exhaustion is
    /// the only growth policy. The slab is NOT copied and NOT owned:
    /// the caller must keep it alive and unaliased for the arena's
    /// whole life (that loan is the contract of `ArenaBacking::Caller`).
    pub fn with_backing(scope: Scope, backing: ArenaBacking<'_>) -> Arena {
        match backing {
            ArenaBacking::Global => Arena::new(scope, 0, usize::MAX),
            ArenaBacking::Caller(slab) => {
                let len = slab.len();
                let ptr = slab.as_mut_ptr();
                let mut a = Arena::new(scope, 0, len);
                let inner = a.inner.get_mut();
                inner.capacity = len;
                inner.chunks.push(Chunk { ptr, len });
                inner.offs.push(0);
                a
            }
        }
    }

    pub fn scope(&self) -> Scope {
        self.scope
    }

    pub fn max(&self) -> usize {
        self.max
    }

    /// Bytes consumed right now (logical bump position).
    pub fn used(&self) -> usize {
        self.used.get()
    }

    /// High-water mark of `used` since construction (SPEC §7.5.3).
    pub fn high_water(&self) -> usize {
        self.high.get()
    }

    fn bump_used(&self, delta: usize) {
        let u = self.used.get() + delta;
        self.used.set(u);
        if u > self.high.get() {
            self.high.set(u);
        }
    }

    /// Allocate `len` bytes (zero in a fresh chunk; a chunk reused
    /// after `rewind`, `reset` or `renew` keeps its old bytes, so
    /// every caller writes the slice before reading it). The returned
    /// slice lives in one
    /// chunk (contiguity is guaranteed — this is what lets the
    /// statement arena address a stored row by logical position via
    /// `slice_at`).
    // `&self` -> `&mut [u8]` is the arena's founding pattern
    // (UnsafeCell interior mutability; bump discipline guarantees
    // non-overlap — see the module safety notes).
    #[allow(clippy::mut_from_ref)]
    pub fn alloc(&self, len: usize) -> Result<&mut [u8], ArenaError> {
        self.alloc_pos(len).map(|(_, s)| s)
    }

    /// Like `alloc`, but also returns the slice's logical position
    /// (the `pos` half of an `ABytes` handle resolvable by
    /// `slice_at`). Padding is arena-internal, so positions can
    /// only be minted here.
    #[allow(clippy::mut_from_ref)]
    pub fn alloc_pos(&self, len: usize) -> Result<(usize, &mut [u8]), ArenaError> {
        let inner = unsafe { &mut *self.inner.get() };
        // Try the current (last) chunk.
        if !inner.chunks.is_empty() {
            let last_i = inner.chunks.len() - 1;
            let cur = inner.offs[last_i];
            let aligned = (cur + (ALIGN - 1)) & !(ALIGN - 1);
            if aligned + len <= inner.chunks[last_i].len {
                let pad = aligned - cur;
                inner.offs[last_i] = aligned + len;
                self.bump_used(pad + len);
                let base: usize = inner.offs[..last_i].iter().sum();
                let s = inner.range_mut(last_i, aligned, len);
                return Ok((base + aligned, s));
            }
        }
        // Need a new chunk. Caller-backed arenas never grow.
        if inner.capacity >= self.max && !inner.chunks.is_empty() {
            return Err(ArenaError {
                scope: self.scope,
                needed: len.into(),
            });
        }
        let last_cap = inner.chunks.last().map_or(0, |c| c.len);
        let Some(new_cap) = next_cap(last_cap, inner.capacity, len, self.max) else {
            return Err(ArenaError {
                scope: self.scope,
                needed: len.into(),
            });
        };
        let raw: *mut [u8] = Box::into_raw(alloc::vec![0u8; new_cap].into_boxed_slice());
        let ptr = raw.cast::<u8>();
        inner.owned.push(raw);
        inner.capacity += new_cap;
        inner.chunks.push(Chunk { ptr, len: new_cap });
        let base: usize = inner.offs.iter().sum();
        inner.offs.push(len);
        self.bump_used(len);
        let last_i = inner.chunks.len() - 1;
        Ok((base, inner.range_mut(last_i, 0, len)))
    }

    /// Allocate and copy `data` in; returns the stored copy.
    #[allow(clippy::mut_from_ref)]
    pub fn alloc_copy(&self, data: &[u8]) -> Result<&[u8], ArenaError> {
        let out = self.alloc(data.len())?;
        out.copy_from_slice(data);
        // SAFETY: reborrow the just-written slice as shared. The arena
        // never hands overlapping mutable slices (bump discipline),
        // and the copy is complete before this reference exists.
        let ptr = out.as_ptr();
        Ok(unsafe { core::slice::from_raw_parts(ptr, data.len()) })
    }

    /// Allocate, copy `data` in, and return its `ABytes` handle.
    pub fn alloc_copy_handle(&self, data: &[u8]) -> Result<ABytes, ArenaError> {
        let (pos, out) = self.alloc_pos(data.len())?;
        out.copy_from_slice(data);
        Ok(ABytes {
            pos: pos as u32,
            len: data.len() as u32,
        })
    }

    /// The handle of `data` when it already lies in this arena (a
    /// slice of bytes it handed out, such as the statement text the
    /// lexer reads), else a copy's (v0.17 review fix: a statement's
    /// names and string literals cost no arena beyond its text). Only
    /// addresses are compared; stored bytes are never written again.
    /// (The tiny profile, no `query`, copies: its statements are
    /// short, and the lookup would cost it code.)
    pub fn handle_or_copy(&self, data: &[u8]) -> Result<ABytes, ArenaError> {
        #[cfg(feature = "query")]
        if let Some(h) = self.handle_of(data) {
            return Ok(h);
        }
        self.alloc_copy_handle(data)
    }

    /// `handle_or_copy`'s lookup.
    #[cfg(feature = "query")]
    pub(crate) fn handle_of(&self, data: &[u8]) -> Option<ABytes> {
        let inner = unsafe { &*self.inner.get() };
        let at = data.as_ptr() as usize;
        let mut base = 0usize;
        for (c, used) in inner.chunks.iter().zip(inner.offs.iter()) {
            let start = c.ptr as usize;
            if at >= start
                && let Some(off) = at.checked_sub(start)
                && off.checked_add(data.len()).is_some_and(|e| e <= *used)
                && let (Ok(pos), Ok(len)) = (
                    u32::try_from(base.saturating_add(off)),
                    u32::try_from(data.len()),
                )
            {
                return Some(ABytes { pos, len });
            }
            base = base.saturating_add(*used);
        }
        None
    }

    /// Consume `bytes` of budget without retaining a slice (used to
    /// charge a scope for fixed per-transaction structures, SPEC
    /// §7.5.4). The bump stays until reset/rewind, exactly like a real
    /// allocation.
    pub fn charge(&self, bytes: usize) -> Result<(), ArenaError> {
        let _ = self.alloc(bytes)?;
        Ok(())
    }

    /// Logical position (checkpoint) — SPEC §7.5.2's per-row rewind is
    /// `checkpoint` + `rewind`.
    pub fn checkpoint(&self) -> usize {
        self.used.get()
    }

    /// Rewind consumption to `mark` (a value from `checkpoint`).
    /// Chunks are retained; handed-out slices beyond the mark must be
    /// considered dead by the caller (the scopes' reset rules, SPEC
    /// §7.5.5, are what make this safe).
    pub fn rewind(&self, mark: usize) {
        debug_assert!(mark <= self.used.get());
        let inner = unsafe { &mut *self.inner.get() };
        let mut remaining = mark;
        for off in inner.offs.iter_mut() {
            if remaining >= *off {
                remaining -= *off;
            } else {
                *off = remaining;
                remaining = 0;
            }
        }
        self.used.set(mark);
    }

    /// Whether the arena holds exactly one chunk of its own: the
    /// shape `renew` keeps for the next scope of its kind (an arena
    /// that grew past its first chunk is dropped instead, so a large
    /// statement's memory is not held after it ends).
    pub fn reusable(&mut self) -> bool {
        let inner = self.inner.get_mut();
        inner.chunks.len() == 1 && inner.owned.len() == 1
    }

    /// Empty the arena for a new scope with the budget `max` whose
    /// first allocation is `first` bytes: as a fresh
    /// `Arena::new(scope, _, max)` (consumption and the high-water
    /// mark forgotten). Only for an arena that is `reusable` and whose
    /// chunk is exactly the one a fresh arena's first `alloc_pos(first)`
    /// would add, so every later allocation, growth and exhaustion is
    /// the fresh arena's; otherwise `None` (the caller builds a new one).
    pub fn renew(mut self, max: usize, first: usize) -> Option<Arena> {
        let have = self.inner.get_mut().chunks.first().map(|c| c.len);
        if !self.reusable() || have != next_cap(0, 0, first, max) {
            return None;
        }
        for off in self.inner.get_mut().offs.iter_mut() {
            *off = 0;
        }
        self.used.set(0);
        self.high.set(0);
        Some(Arena { max, ..self })
    }

    /// A copy of this arena's bytes: every handle this arena gave
    /// resolves in the copy too (v0.17, `attach_index`: a catalog
    /// lent to another database's statement).
    #[cfg(feature = "attach_index")]
    pub(crate) fn duplicate(&self) -> Result<Arena, ArenaError> {
        let used = self.used.get();
        let out = Arena::new(self.scope, 0, self.max.max(used.saturating_add(ALIGN)));
        if used > 0 {
            let mut to = out.alloc(used)?;
            let inner = unsafe { &*self.inner.get() };
            for (i, n) in inner.offs.iter().enumerate() {
                let (a, b) = to.split_at_mut((*n).min(to.len()));
                a.copy_from_slice(inner.range(i, 0, a.len()));
                to = b;
            }
        }
        Ok(out)
    }

    /// O(1) reset: all consumption forgotten, chunks retained.
    pub fn reset(&self) {
        let inner = unsafe { &mut *self.inner.get() };
        for off in inner.offs.iter_mut() {
            *off = 0;
        }
        self.used.set(0);
    }

    /// Read back the `len` bytes stored at logical position `pos` by a
    /// single `alloc` call (the statement arena's row addressing).
    /// Returns `None` if the range is not inside one chunk — which
    /// cannot happen for a range produced by one `alloc`, and the
    /// caller treats as corruption of its own bookkeeping.
    pub fn slice_at(&self, pos: usize, len: usize) -> Option<&[u8]> {
        let inner = unsafe { &*self.inner.get() };
        let mut base = 0usize;
        for i in 0..inner.chunks.len() {
            let used_here = inner.offs[i];
            if pos >= base && pos + len <= base + used_here {
                let start = pos - base;
                return Some(inner.range(i, start, len));
            }
            base += used_here;
        }
        None
    }
}

/// The slot one emptied arena waits in between two scopes of its kind
/// (a connection's spare statement arena): the next scope takes it
/// instead of allocating, and zeroing, a new first chunk. Shared
/// between the connection and its live statements' `HomedArena`s.
#[derive(Clone, Default)]
pub struct ArenaSlot(alloc::rc::Rc<Cell<Option<Arena>>>);

/// An arena that parks itself in its `ArenaSlot` when it drops, if it
/// is `reusable` (one chunk of its own). Derefs to the arena. It holds
/// no borrow, so dropping it constrains no lifetime of its owner.
pub struct HomedArena {
    arena: Arena,
    slot: ArenaSlot,
}

impl HomedArena {
    /// The arena waiting in `slot` emptied for a scope of budget `max`
    /// whose first allocation is `first` bytes (`Arena::renew`), else
    /// `Arena::new(scope, initial, max)`.
    pub fn take_or_new(
        slot: &ArenaSlot,
        scope: Scope,
        initial: usize,
        max: usize,
        first: usize,
    ) -> HomedArena {
        let arena = slot
            .0
            .take()
            .and_then(|a| a.renew(max, first))
            .unwrap_or_else(|| Arena::new(scope, initial, max));
        HomedArena::home(arena, slot)
    }

    /// Record this arena's errors' names in `notes` (v0.17, #54,
    /// `sql`).
    #[cfg(feature = "sql")]
    pub(crate) fn set_notes(&mut self, notes: &alloc::rc::Rc<crate::error::Notes>) {
        self.arena.notes = Some(notes.clone());
    }

    /// `arena`, parked in `slot` when it drops.
    pub fn home(arena: Arena, slot: &ArenaSlot) -> HomedArena {
        HomedArena {
            arena,
            slot: slot.clone(),
        }
    }
}

impl core::ops::Deref for HomedArena {
    type Target = Arena;
    fn deref(&self) -> &Arena {
        &self.arena
    }
}

impl Drop for HomedArena {
    fn drop(&mut self) {
        if self.arena.reusable() {
            let empty = Arena::new(self.arena.scope, 0, 0);
            self.slot
                .0
                .set(Some(core::mem::replace(&mut self.arena, empty)));
        }
    }
}

/// An offset+length handle into an `Arena` (for text/blobs stored in a
/// scope). Resolves via the owning arena; deliberately not a reference,
/// so structures holding handles are not self-referential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ABytes {
    pub pos: u32,
    pub len: u32,
}

impl ABytes {
    pub const EMPTY: ABytes = ABytes { pos: 0, len: 0 };
}

/// A growable array whose storage lives in this module (SPEC §7.5.1).
/// Used for small metadata (cell tables, descent stacks, catalog
/// entries); bulk byte payloads go through `Arena` instead.
///
/// It grows and frees like a `Vec<T>`, and becomes one (and back)
/// without copying. (Size: it is not a `Vec` inside, because that
/// compiles its growth, insertion and drop code once per element type,
/// 10 KB of `max`. Here they are [`Raw`]'s, compiled once.)
pub struct AVec<T> {
    raw: Raw,
    of: PhantomData<T>,
}

// SAFETY: an `AVec<T>` owns its elements like a `Vec<T>`, and hands them
// out only under the same borrows.
#[allow(unsafe_code)]
unsafe impl<T: Send> Send for AVec<T> {}
// SAFETY: as above.
#[allow(unsafe_code)]
unsafe impl<T: Sync> Sync for AVec<T> {}

/// The allocation of an [`AVec`], whatever its elements are: each routine
/// is told their layout (`el`, always `T`'s) instead.
///
/// `ptr` is what `Vec<T>` would hold: from the global allocator, with the
/// layout of `[T; cap]`, or dangling and aligned when that is zero bytes.
/// `cap` is 0 when `T` has no size. The first `len` elements are
/// initialized, and `len <= cap` unless `T` has no size.
struct Raw {
    ptr: NonNull<u8>,
    len: usize,
    cap: usize,
}

#[allow(unsafe_code)]
impl Raw {
    /// Make the allocation exactly `cap` elements, which is more than it
    /// has. False, and nothing changed, when the size overflows or the
    /// allocator refuses.
    ///
    /// # Safety
    /// `el` is the layout of the elements.
    unsafe fn resize(&mut self, cap: usize, el: Layout) -> bool {
        let Some(size) = cap.checked_mul(el.size()) else {
            return false;
        };
        let Ok(to) = Layout::from_size_align(size, el.align()) else {
            return false;
        };
        if size == 0 {
            return true;
        }
        // SAFETY: `to` is not empty. A `cap` that is not 0 means that
        // `ptr` came from the global allocator with the layout
        // `cap * size`, which was valid then.
        let p = unsafe {
            if self.cap == 0 {
                alloc::alloc::alloc(to)
            } else {
                let from = Layout::from_size_align_unchecked(self.cap * el.size(), el.align());
                alloc::alloc::realloc(self.ptr.as_ptr(), from, size)
            }
        };
        let Some(p) = NonNull::new(p) else {
            return false;
        };
        self.ptr = p;
        self.cap = cap;
        true
    }

    /// Room for `more` elements after the ones there are, at least
    /// doubling an allocation that is too small (`Vec`'s growth). False
    /// as in [`Raw::resize`].
    ///
    /// # Safety
    /// `el` is the layout of the elements.
    #[inline(never)]
    unsafe fn try_reserve(&mut self, more: usize, el: Layout) -> bool {
        let Some(need) = self.len.checked_add(more) else {
            return false;
        };
        if need <= self.cap || el.size() == 0 {
            return true;
        }
        let least = if el.size() == 1 { 8 } else { 4 };
        let cap = need.max(self.cap.saturating_mul(2)).max(least);
        // SAFETY: the caller's; `cap >= need > self.cap`.
        unsafe { self.resize(cap, el) }
    }

    /// `try_reserve`, ending like `Vec` when there is no memory.
    ///
    /// # Safety
    /// `el` is the layout of the elements.
    #[inline]
    unsafe fn reserve(&mut self, more: usize, el: Layout) {
        // SAFETY: the caller's.
        if more > self.cap.wrapping_sub(self.len) && !unsafe { self.try_reserve(more, el) } {
            alloc::alloc::handle_alloc_error(el);
        }
    }

    /// Move the element at `v` to the end.
    ///
    /// # Safety
    /// `el` is the layout of the elements, and `v` points to one that the
    /// caller gives away.
    #[cfg_attr(target_os = "none", inline(never))]
    #[cfg_attr(not(target_os = "none"), inline)]
    unsafe fn push(&mut self, v: *const u8, el: Layout) {
        // SAFETY: there is room for the element after `reserve`, and `v`
        // is no part of the allocation, which `self` borrows alone.
        unsafe {
            self.reserve(1, el);
            let to = self.ptr.as_ptr().add(self.len * el.size());
            core::ptr::copy_nonoverlapping(v, to, el.size());
        }
        self.len += 1;
    }

    /// Put the `n` elements at `v` where the `del` elements from `at` were.
    ///
    /// # Safety
    /// `el` is the layout of the elements; `at + del <= len`; the caller
    /// gives away the elements at `v`, and has taken or dropped those at
    /// `at..at + del`.
    #[cfg_attr(target_os = "none", inline(never))]
    #[cfg_attr(not(target_os = "none"), inline)]
    unsafe fn splice(&mut self, at: usize, del: usize, v: *const u8, n: usize, el: Layout) {
        let size = el.size();
        // SAFETY: after `reserve` the allocation holds `len + n`
        // elements, so both ranges are inside it; `v` is no part of it.
        unsafe {
            self.reserve(n, el);
            let p = self.ptr.as_ptr().add(at * size);
            let tail = self.len - at - del;
            if tail > 0 && n != del {
                core::ptr::copy(p.add(del * size), p.add(n * size), tail * size);
            }
            core::ptr::copy_nonoverlapping(v, p, n * size);
            self.len = at + n + tail;
        }
    }

    /// Free the allocation. (Size: this reads `self` and does not mark it
    /// empty, so LLVM need not assume that a caller's memory changed.)
    ///
    /// # Safety
    /// `el` is the layout of the elements, and nothing uses the
    /// allocation afterwards.
    #[cfg_attr(target_os = "none", inline(never))]
    unsafe fn free(&self, el: Layout) {
        let size = self.cap * el.size();
        if size != 0 {
            // SAFETY: the allocation was made with this layout.
            unsafe {
                let of = Layout::from_size_align_unchecked(size, el.align());
                alloc::alloc::dealloc(self.ptr.as_ptr(), of);
            }
        }
    }
}

#[allow(unsafe_code)]
impl<T> AVec<T> {
    const EL: Layout = Layout::new::<T>();

    // (Size: one copy on a microcontroller, not one in about every
    // function: 4 KB of `max`.)
    #[cfg_attr(all(target_os = "none", feature = "query"), inline(never))]
    pub fn new() -> AVec<T> {
        AVec {
            raw: Raw {
                ptr: NonNull::<T>::dangling().cast(),
                len: 0,
                cap: 0,
            },
            of: PhantomData,
        }
    }
    pub fn with_capacity(cap: usize) -> AVec<T> {
        let mut v = Self::new();
        // SAFETY: `EL` is `T`'s layout.
        if cap > 0 && !unsafe { v.raw.resize(cap, Self::EL) } {
            alloc::alloc::handle_alloc_error(Self::EL);
        }
        v
    }
    /// `v`, without copying its elements.
    fn of(v: Vec<T>) -> AVec<T> {
        let mut v = ManuallyDrop::new(v);
        AVec {
            raw: Raw {
                // SAFETY: a `Vec`'s pointer is never null.
                ptr: unsafe { NonNull::new_unchecked(v.as_mut_ptr().cast()) },
                len: v.len(),
                cap: if size_of::<T>() == 0 { 0 } else { v.capacity() },
            },
            of: PhantomData,
        }
    }
    /// `n` copies of `v` in one allocation (a zero byte fill becomes
    /// one zeroed allocation, not `n` pushes).
    pub fn filled(v: T, n: usize) -> AVec<T>
    where
        T: Clone,
    {
        Self::of(alloc::vec![v; n])
    }
    pub fn extend_from_slice(&mut self, b: &[T])
    where
        T: Copy,
    {
        self.replace_range(self.len(), 0, b);
    }
    /// `extend_from_slice` for elements that are cloned, not copied.
    pub fn extend_cloned(&mut self, b: &[T])
    where
        T: Clone,
    {
        // SAFETY: `EL` is `T`'s layout.
        unsafe { self.raw.reserve(b.len(), Self::EL) };
        for x in b {
            self.push(x.clone());
        }
    }
    /// Move the elements of `b` to the end.
    pub fn append(&mut self, mut b: AVec<T>) {
        let n = core::mem::take(&mut b.raw.len);
        // SAFETY: `b` has forgotten its `n` elements, so they move.
        unsafe {
            let at = self.len();
            self.raw.splice(at, 0, b.raw.ptr.as_ptr(), n, Self::EL);
        }
    }
    /// Keep the first `n` elements (all of them when there are fewer)
    /// and return the rest.
    #[must_use]
    pub fn split_off(&mut self, n: usize) -> AVec<T> {
        let mut r = Self::new();
        let n = n.min(self.len());
        let rest = self.len() - n;
        self.raw.len = n;
        // SAFETY: `self` has forgotten the elements after `n`, so they
        // move.
        unsafe {
            let p = self.raw.ptr.as_ptr().add(n * size_of::<T>());
            r.raw.splice(0, 0, p, rest, Self::EL);
        }
        r
    }
    pub fn push(&mut self, v: T) {
        let v = ManuallyDrop::new(v);
        // SAFETY: `v` is not dropped or used here again, so it moves.
        unsafe { self.raw.push((&raw const v).cast(), Self::EL) };
    }
    pub fn pop(&mut self) -> Option<T> {
        self.raw.len = self.raw.len.checked_sub(1)?;
        // SAFETY: the element after the new length was initialized, and
        // `self` has just forgotten it.
        Some(unsafe { self.raw.ptr.cast::<T>().add(self.raw.len).read() })
    }
    /// Reserve room for `n` more elements, reporting an allocation
    /// the global allocator refuses (or a size overflow) as
    /// statement-arena exhaustion instead of aborting (v0.16: the
    /// function library's large results — `zeroblob(N)`,
    /// `printf('%*d', N, ...)` — size their buffers through this).
    pub fn try_reserve(&mut self, n: usize) -> Result<(), ArenaError> {
        // SAFETY: `EL` is `T`'s layout.
        if unsafe { self.raw.try_reserve(n, Self::EL) } {
            return Ok(());
        }
        Err(ArenaError {
            scope: Scope::Statement,
            needed: n.into(),
        })
    }
    pub fn len(&self) -> usize {
        self.raw.len
    }
    pub fn is_empty(&self) -> bool {
        self.raw.len == 0
    }
    pub fn clear(&mut self) {
        self.truncate(0);
    }
    pub fn as_slice(&self) -> &[T] {
        // SAFETY: `ptr` is aligned and its first `len` elements are
        // initialized; they are borrowed like `self`.
        unsafe { core::slice::from_raw_parts(self.raw.ptr.cast().as_ptr(), self.raw.len) }
    }
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        // SAFETY: as in `as_slice`, borrowed alone.
        unsafe { core::slice::from_raw_parts_mut(self.raw.ptr.cast().as_ptr(), self.raw.len) }
    }
    pub fn iter(&self) -> core::slice::Iter<'_, T> {
        self.as_slice().iter()
    }
    /// Insert `v` at `idx`, shifting later elements up; an index
    /// past the end appends (never panics).
    pub fn insert_at(&mut self, idx: usize, v: T) {
        let i = idx.min(self.len());
        let v = ManuallyDrop::new(v);
        // SAFETY: `i <= len`; `v` is not dropped or used here again, so
        // it moves.
        unsafe { self.raw.splice(i, 0, (&raw const v).cast(), 1, Self::EL) };
    }
    /// Keep the first `n` elements (all of them when there are
    /// fewer).
    #[cfg_attr(target_os = "none", inline(never))]
    pub fn truncate(&mut self, n: usize) {
        let gone = self.len().saturating_sub(n);
        self.raw.len -= gone;
        if needs_drop::<T>() {
            // SAFETY: the `gone` elements after the new length were
            // initialized, and `self` has just forgotten them.
            unsafe {
                let p = self.raw.ptr.cast::<T>().add(self.raw.len);
                core::ptr::slice_from_raw_parts_mut(p.as_ptr(), gone).drop_in_place();
            }
        }
    }
    /// Remove the first `n` elements (all of them when there are
    /// fewer), shifting the rest down.
    pub fn remove_front(&mut self, n: usize) {
        *self = self.split_off(n);
    }
    /// Replace the elements in `at..at + del` (clamped to the
    /// length) by `ins`, in place: only the elements after the
    /// range move (v0.16, `json`: a JSONB header resized while
    /// parsing shifts just its container's payload).
    pub fn replace_range(&mut self, at: usize, del: usize, ins: &[T])
    where
        T: Copy,
    {
        let at = at.min(self.len());
        let del = del.min(self.len() - at);
        // SAFETY: `at + del <= len`, and `T` is `Copy`: it has no drop
        // and `ins` keeps its elements.
        unsafe {
            self.raw
                .splice(at, del, ins.as_ptr().cast(), ins.len(), Self::EL);
        }
    }
    /// Insert `v` at `at`, shifting later elements up (panics if
    /// `at > len`, like `Vec::insert`).
    pub fn insert(&mut self, at: usize, v: T) {
        assert!(at <= self.len());
        self.insert_at(at, v);
    }
    /// Remove and return the element at `idx`, shifting later ones
    /// down; `None` (nothing removed) past the end (v0.16, `attach`:
    /// DETACH closes up the database list).
    pub fn remove_at(&mut self, idx: usize) -> Option<T> {
        let n = self.len().checked_sub(idx)?.checked_sub(1)?;
        self.raw.len -= 1;
        // SAFETY: `idx` was inside the vector, with `n` elements after
        // it; the one at `idx` moves out before they take its place.
        unsafe {
            let p = self.raw.ptr.cast::<T>().add(idx);
            let v = p.read();
            p.copy_from(p.add(1), n);
            Some(v)
        }
    }
}

// Size: an `AVec` is dropped in about every function, and `Vec`'s own
// drop code is inlined there. This one is a call that only reads the
// vector (see `Raw::free`), which is 5 % of the whole program on a
// microcontroller.
impl<T> Drop for AVec<T> {
    #[allow(unsafe_code)]
    #[cfg_attr(target_os = "none", inline(never))]
    fn drop(&mut self) {
        // SAFETY: the elements are dropped here once, then their
        // allocation, and nothing reads the vector after its own drop.
        unsafe {
            if needs_drop::<T>() {
                core::ptr::drop_in_place(self.as_mut_slice());
            }
            self.raw.free(Self::EL);
        }
    }
}

impl<T> Default for AVec<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Clone> Clone for AVec<T> {
    fn clone(&self) -> Self {
        // Without a drop they are nearly always bytes and numbers, which
        // `to_vec` copies in one go.
        if !needs_drop::<T>() {
            return Self::of(self.as_slice().to_vec());
        }
        let mut r = Self::with_capacity(self.len());
        for x in self.iter() {
            r.push(x.clone());
        }
        r
    }
}

impl<T: PartialEq> PartialEq for AVec<T> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<T: Eq> Eq for AVec<T> {}

impl<T: core::fmt::Debug> core::fmt::Debug for AVec<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<T> FromIterator<T> for AVec<T> {
    fn from_iter<I: IntoIterator<Item = T>>(it: I) -> Self {
        let it = it.into_iter();
        let mut r = Self::with_capacity(it.size_hint().0);
        for x in it {
            r.push(x);
        }
        r
    }
}

/// What is left of an [`AVec`] that is read by value. (Size: not `Vec`'s
/// iterator, for the same reason as `AVec`: 1.2 KB of `max`.)
pub struct IntoIter<T> {
    /// (The elements before `at` are gone.)
    raw: Raw,
    at: usize,
    of: PhantomData<T>,
}
impl<T> Iterator for IntoIter<T> {
    type Item = T;
    #[cfg_attr(target_os = "none", inline(never))]
    #[allow(unsafe_code)]
    fn next(&mut self) -> Option<T> {
        if self.at == self.raw.len {
            return None;
        }
        // SAFETY: the elements in `at..len` are initialized, and this one
        // is not in that range any more.
        let v = unsafe { self.raw.ptr.cast::<T>().add(self.at).read() };
        self.at += 1;
        Some(v)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.raw.len - self.at;
        (n, Some(n))
    }
}
impl<T> ExactSizeIterator for IntoIter<T> {}
impl<T> DoubleEndedIterator for IntoIter<T> {
    #[allow(unsafe_code)]
    fn next_back(&mut self) -> Option<T> {
        if self.at == self.raw.len {
            return None;
        }
        self.raw.len -= 1;
        // SAFETY: as in `next`.
        Some(unsafe { self.raw.ptr.cast::<T>().add(self.raw.len).read() })
    }
}
impl<T> Drop for IntoIter<T> {
    #[allow(unsafe_code)]
    #[cfg_attr(target_os = "none", inline(never))]
    fn drop(&mut self) {
        // SAFETY: the elements in `at..len` are initialized and dropped
        // here once, then their allocation (`AVec`'s, whose layout `EL`
        // describes).
        unsafe {
            if needs_drop::<T>() {
                let p = self.raw.ptr.cast::<T>().add(self.at);
                core::ptr::slice_from_raw_parts_mut(p.as_ptr(), self.raw.len - self.at)
                    .drop_in_place();
            }
            self.raw.free(AVec::<T>::EL);
        }
    }
}
impl<T> IntoIterator for AVec<T> {
    type Item = T;
    type IntoIter = IntoIter<T>;
    #[allow(unsafe_code)]
    fn into_iter(self) -> IntoIter<T> {
        let me = ManuallyDrop::new(self);
        IntoIter {
            // SAFETY: `me` is not dropped or used again, so its
            // allocation moves.
            raw: unsafe { core::ptr::read(&raw const me.raw) },
            at: 0,
            of: PhantomData,
        }
    }
}

// SAFETY: as for `AVec`.
#[allow(unsafe_code)]
unsafe impl<T: Send> Send for IntoIter<T> {}
// SAFETY: as for `AVec`.
#[allow(unsafe_code)]
unsafe impl<T: Sync> Sync for IntoIter<T> {}

impl<T> core::ops::Index<usize> for AVec<T> {
    type Output = T;
    fn index(&self, i: usize) -> &T {
        &self.as_slice()[i]
    }
}
impl<T> core::ops::IndexMut<usize> for AVec<T> {
    fn index_mut(&mut self, i: usize) -> &mut T {
        &mut self.as_mut_slice()[i]
    }
}

// ---------- the shared stable sort (v0.17 size pass) ----------

/// Runs this short are insertion-sorted before the merge passes.
#[cfg_attr(not(feature = "query"), allow(dead_code))] // the tiny profile sorts nothing
const SORT_RUN: usize = 12;

/// Stably sort the index list `v` under `cmp`: afterwards no index
/// is followed by one that `cmp` orders `Less` than it, and indexes
/// `cmp` calls `Equal` keep their relative order. `cmp` sees the
/// indexes, not the elements they name, so this one non-generic
/// routine serves every sort in the crate (v0.17 size pass: one
/// copy instead of a `slice::sort` instantiation per element type
/// and comparator).
///
/// A bottom-up merge sort: runs of `SORT_RUN` are insertion-sorted
/// in place, then merged pairwise between `v` and one scratch buffer
/// of the same length. An element moves ahead of an earlier one only
/// when `cmp(later, earlier)` is `Less` — `slice::sort_by`'s rule —
/// so for a total order the output is exactly `sort_by`'s. Never
/// panics, whatever `cmp` returns.
#[cfg_attr(not(feature = "query"), allow(dead_code))] // the tiny profile sorts nothing
pub(crate) fn sort_idx(v: &mut [usize], cmp: &mut dyn FnMut(usize, usize) -> core::cmp::Ordering) {
    use core::cmp::Ordering::Less;
    let n = v.len();
    if n < 2 {
        return;
    }
    // Already in order, or strictly against it (reversing is then
    // stable: no two are equal), costs one pass — an ORDER BY over
    // rows that arrive sorted, either way, does not pay the merges.
    let (mut asc, mut desc) = (true, true);
    for w in v.windows(2) {
        if let [p, x] = *w {
            if cmp(x, p) == Less {
                asc = false;
            } else {
                desc = false;
            }
        }
        if !asc && !desc {
            break;
        }
    }
    if asc {
        return;
    }
    if desc {
        v.reverse();
        return;
    }
    let mut lo = 0usize;
    while lo < n {
        let hi = lo.saturating_add(SORT_RUN).min(n);
        for i in lo.saturating_add(1)..hi {
            let mut j = i;
            while j > lo {
                let (Some(&x), Some(&p)) = (v.get(j), v.get(j - 1)) else {
                    break;
                };
                if cmp(x, p) != Less {
                    break;
                }
                v.swap(j - 1, j);
                j -= 1;
            }
        }
        lo = hi;
    }
    if n <= SORT_RUN {
        return;
    }
    let mut buf: AVec<usize> = AVec::with_capacity(n);
    buf.extend_from_slice(v);
    let mut in_buf = false;
    {
        let (mut src, mut dst): (&mut [usize], &mut [usize]) = (v, buf.as_mut_slice());
        let mut width = SORT_RUN;
        while width < n {
            let mut lo = 0usize;
            while lo < n {
                let mid = lo.saturating_add(width).min(n);
                let hi = mid.saturating_add(width).min(n);
                let (mut i, mut j) = (lo, mid);
                for k in lo..hi {
                    let take_right = j < hi
                        && (i >= mid
                            || match (src.get(i), src.get(j)) {
                                (Some(&x), Some(&y)) => cmp(y, x) == Less,
                                _ => false,
                            });
                    let pick = if take_right {
                        j += 1;
                        src.get(j - 1)
                    } else {
                        i += 1;
                        src.get(i - 1)
                    };
                    if let (Some(d), Some(&x)) = (dst.get_mut(k), pick) {
                        *d = x;
                    }
                }
                lo = hi;
            }
            core::mem::swap(&mut src, &mut dst);
            in_buf = !in_buf;
            width = width.saturating_mul(2);
        }
    }
    if in_buf {
        for (d, s) in v.iter_mut().zip(buf.iter()) {
            *d = *s;
        }
    }
}

/// The stable sort permutation of `0..n` under `cmp` (see
/// `sort_idx`): position `k` of the result holds the index of the
/// element that sorts `k`-th.
#[cfg_attr(not(feature = "query"), allow(dead_code))] // the tiny profile sorts nothing
pub(crate) fn sort_perm(
    n: usize,
    cmp: &mut dyn FnMut(usize, usize) -> core::cmp::Ordering,
) -> AVec<usize> {
    let mut p: AVec<usize> = (0..n).collect();
    sort_idx(p.as_mut_slice(), cmp);
    p
}

/// Rearrange a sequence by `perm` (from `sort_perm`): afterwards
/// position `k` holds what position `perm[k]` held. `swap(a, b)`
/// exchanges two positions of the sequence; both are always below
/// `perm.len()`. One pass over the permutation's cycles, so each
/// element moves at most once per cycle step; entries out of range
/// (never produced by `sort_perm`) are skipped, not followed.
#[cfg_attr(not(feature = "query"), allow(dead_code))] // the tiny profile sorts nothing
pub(crate) fn apply_perm(mut perm: AVec<usize>, swap: &mut dyn FnMut(usize, usize)) {
    let p = perm.as_mut_slice();
    let n = p.len();
    for i in 0..n {
        let mut cur = i;
        while let Some(slot) = p.get_mut(cur) {
            let next = *slot;
            *slot = cur;
            if next == i || next == cur || next >= n {
                break;
            }
            swap(cur, next);
            cur = next;
        }
    }
}

/// Swap the `size` bytes at `a` and `b`.
///
/// # Safety
/// As `core::ptr::swap_nonoverlapping`.
#[allow(unsafe_code)]
#[cfg_attr(not(feature = "query"), allow(dead_code))] // the tiny profile sorts nothing
#[inline(never)]
unsafe fn swap_bytes(a: *mut u8, b: *mut u8, size: usize) {
    // SAFETY: the caller's.
    unsafe { core::ptr::swap_nonoverlapping(a, b, size) }
}

/// Stably sort `v` by `cmp`, exactly as `slice::sort_by` would for a
/// total order, through the shared `sort_perm` (v0.17 size pass:
/// only this thin adapter is instantiated per element type).
#[cfg_attr(not(feature = "query"), allow(dead_code))] // the tiny profile sorts nothing
pub(crate) fn sort_by<T>(v: &mut [T], cmp: &mut dyn FnMut(&T, &T) -> core::cmp::Ordering) {
    let perm = {
        let s: &[T] = v;
        sort_perm(s.len(), &mut |a, b| match (s.get(a), s.get(b)) {
            (Some(x), Some(y)) => cmp(x, y),
            _ => core::cmp::Ordering::Equal,
        })
    };
    let (n, size) = (v.len(), size_of::<T>());
    let base = v.as_mut_ptr().cast::<u8>();
    apply_perm(perm, &mut |a, b| {
        if a != b && a < n && b < n {
            // SAFETY: `a` and `b` are different elements of `v`, which
            // nothing else reads meanwhile; whole elements swap places,
            // so each stays a valid `T`. (By bytes: one copy of the code
            // serves every element type.)
            #[allow(unsafe_code)]
            unsafe {
                swap_bytes(base.add(a * size), base.add(b * size), size);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renew_keeps_only_a_fresh_first_chunk() {
        // A one-chunk arena renews: emptied, high-water forgotten, and
        // its chunk serves the next scope's allocations.
        let mut a = Arena::new(Scope::Statement, 0, 1 << 20);
        let _ = a.alloc_copy(b"first statement").expect("alloc");
        assert!(a.reusable());
        let b = a.renew(1 << 20, 10).expect("renew");
        assert_eq!((b.used(), b.high_water()), (0, 0));
        let h = b.alloc_copy_handle(b"second").expect("alloc");
        assert_eq!(h.pos, 0);
        assert_eq!(b.slice_at(0, 6), Some(&b"second"[..]));
        // A first allocation a fresh arena would give a larger chunk,
        // or a budget a fresh arena would cap, refuses it.
        let mut c = Arena::new(Scope::Statement, 0, 1 << 20);
        let _ = c.alloc(8).expect("alloc");
        assert!(c.reusable());
        assert!(
            Arena::new(Scope::Statement, 0, 1 << 20)
                .renew(1 << 20, 0)
                .is_none()
        );
        let c = c.renew(1 << 20, 5000);
        assert!(c.is_none());
        let d = Arena::new(Scope::Statement, 0, 1 << 20);
        let _ = d.alloc(8).expect("alloc");
        assert!(d.renew(1024, 8).is_none());
        // An arena that grew past its first chunk is not kept.
        let mut e = Arena::new(Scope::Statement, 0, 1 << 20);
        let _ = e.alloc(4000).expect("alloc");
        let _ = e.alloc(4000).expect("grow");
        assert!(!e.reusable());
        assert!(e.renew(1 << 20, 8).is_none());
    }

    #[test]
    fn homed_arena_parks_itself() {
        let slot = ArenaSlot::default();
        let a = HomedArena::take_or_new(&slot, Scope::Statement, 0, 1 << 20, 3);
        let _ = a.alloc_copy(b"one").expect("alloc");
        drop(a);
        let parked = slot.0.take().expect("parked on drop");
        slot.0.set(Some(parked));
        let b = HomedArena::take_or_new(&slot, Scope::Statement, 0, 1 << 20, 3);
        // The parked arena came back, emptied.
        assert!(slot.0.take().is_none());
        assert_eq!(b.used(), 0);
        let h = b.alloc_copy_handle(b"two").expect("alloc");
        assert_eq!(b.slice_at(h.pos as usize, 3), Some(&b"two"[..]));
    }

    #[test]
    fn bump_and_reset() {
        let a = Arena::new(Scope::Statement, 0, 1024);
        let s = a.alloc_copy(b"hello").expect("alloc");
        assert_eq!(s, b"hello");
        let before = a.used();
        let _ = a.alloc(100).expect("alloc2");
        a.rewind(before);
        assert_eq!(a.used(), before);
        a.reset();
        assert_eq!(a.used(), 0);
        let s2 = a.alloc_copy(b"world").expect("after reset");
        assert_eq!(s2, b"world");
    }

    #[test]
    fn exhaustion_is_an_error_not_a_panic() {
        let a = Arena::new(Scope::Transaction, 0, 64);
        let r = a.alloc(128);
        assert!(matches!(
            r,
            Err(ArenaError {
                scope: Scope::Transaction,
                ..
            })
        ));
    }

    #[test]
    fn copy_arena_resident_bytes_back_in() {
        // Regression (miri, Stacked Borrows): copying bytes that live
        // in this arena back into it must not create a mutable borrow
        // overlapping the source slice.
        let a = Arena::new(Scope::Statement, 0, 1 << 20);
        let pos = a.checkpoint();
        let _ = a.alloc_copy(b"hello arena").expect("alloc");
        let src = a.slice_at(pos, 11).expect("slice");
        let h = a.alloc_copy_handle(src).expect("copy back in");
        assert_eq!(
            a.slice_at(h.pos as usize, h.len as usize),
            Some(&b"hello arena"[..])
        );
        // Force a new chunk while the source is still borrowed.
        let big = a.alloc_copy_handle(&[7u8; 8192]).expect("grow");
        assert_eq!(big.len, 8192);
        assert_eq!(src, b"hello arena");
    }

    #[test]
    fn slice_at_roundtrip() {
        let a = Arena::new(Scope::Statement, 0, 1 << 20);
        let pos = a.checkpoint();
        let _ = a.alloc_copy(b"abcdefghij").expect("alloc");
        let got = a.slice_at(pos, 10).expect("slice");
        assert_eq!(got, b"abcdefghij");
    }

    // ---------- the shared stable sort ----------

    /// A hand-rolled xorshift PRNG (deterministic, no dependencies).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }
    }

    /// The reference: a stable insertion sort (obviously correct).
    fn reference<T: Clone>(v: &[T], less: &dyn Fn(&T, &T) -> bool) -> Vec<T> {
        let mut out: Vec<T> = Vec::new();
        for x in v {
            let mut at = out.len();
            while at > 0 && less(x, &out[at - 1]) {
                at -= 1;
            }
            out.insert(at, x.clone());
        }
        out
    }

    /// Sort `(key, original position)` pairs by key alone through the
    /// shared sort; the positions witness stability.
    fn by_key(keys: &[i64]) -> Vec<(i64, usize)> {
        let mut v: Vec<(i64, usize)> = keys.iter().copied().zip(0..).collect();
        sort_by(&mut v, &mut |a, b| a.0.cmp(&b.0));
        v
    }

    fn check(keys: &[i64]) {
        let got = by_key(keys);
        let pairs: Vec<(i64, usize)> = keys.iter().copied().zip(0..).collect();
        let want = reference(&pairs, &|a, b| a.0 < b.0);
        assert_eq!(got, want, "keys {keys:?}");
    }

    #[test]
    fn sort_empty_and_one() {
        check(&[]);
        check(&[7]);
        assert!(sort_perm(0, &mut |_, _| core::cmp::Ordering::Equal).is_empty());
        assert_eq!(
            sort_perm(1, &mut |_, _| core::cmp::Ordering::Less).as_slice(),
            &[0]
        );
    }

    #[test]
    fn sort_is_stable_on_all_equal() {
        for n in [2usize, 11, 12, 13, 24, 25, 100] {
            let keys: Vec<i64> = (0..n).map(|_| 5).collect();
            let got = by_key(&keys);
            let pos: Vec<usize> = got.iter().map(|p| p.1).collect();
            assert_eq!(pos, (0..n).collect::<Vec<_>>(), "n {n}");
        }
    }

    #[test]
    fn sort_reverse_and_sorted_runs_around_the_cutoff() {
        for n in [
            SORT_RUN - 1,
            SORT_RUN,
            SORT_RUN + 1,
            2 * SORT_RUN - 1,
            2 * SORT_RUN,
            2 * SORT_RUN + 1,
            4 * SORT_RUN + 3,
            257,
        ] {
            let rev: Vec<i64> = (0..n as i64).rev().collect();
            check(&rev);
            let fwd: Vec<i64> = (0..n as i64).collect();
            check(&fwd);
            // Descending with ties: not reversed wholesale (that
            // would break stability), merged.
            let rev_ties: Vec<i64> = (0..n as i64).rev().map(|i| i / 2).collect();
            check(&rev_ties);
            // Sorted but for the last element.
            let mut late: Vec<i64> = (0..n as i64).collect();
            late.push(-1);
            check(&late);
            // Two interleaved runs of equal keys.
            let saw: Vec<i64> = (0..n as i64).map(|i| i % 3).collect();
            check(&saw);
        }
    }

    #[test]
    fn sort_matches_a_stable_reference_on_random_input() {
        let mut r = Rng(0x9E37_79B9_7F4A_7C15);
        for round in 0..400 {
            let n = r.below(if round % 10 == 0 { 600 } else { 70 }) as usize;
            // Few distinct keys, so ties (and stability) matter.
            let span = 1 + r.below(if round % 3 == 0 { 4 } else { 1000 }) as i64;
            let keys: Vec<i64> = (0..n)
                .map(|_| r.below(span as u64) as i64 - span / 2)
                .collect();
            check(&keys);
        }
    }

    #[test]
    fn sort_by_descending_comparator_keeps_ties_in_order() {
        let mut r = Rng(42);
        let keys: Vec<i64> = (0..300).map(|_| r.below(9) as i64).collect();
        let mut v: Vec<(i64, usize)> = keys.iter().copied().zip(0..).collect();
        sort_by(&mut v, &mut |a, b| b.0.cmp(&a.0));
        let pairs: Vec<(i64, usize)> = keys.iter().copied().zip(0..).collect();
        assert_eq!(v, reference(&pairs, &|a, b| a.0 > b.0));
    }

    #[test]
    fn sort_moves_non_copy_elements() {
        // Owned elements move through `apply_perm`'s swaps intact.
        let mut r = Rng(7);
        let mut v: Vec<AVec<u8>> = (0..90)
            .map(|_| {
                let mut a = AVec::new();
                for _ in 0..r.below(4) {
                    a.push(b'a' + r.below(3) as u8);
                }
                a
            })
            .collect();
        let want = reference(&v, &|a, b| a.as_slice() < b.as_slice());
        sort_by(&mut v, &mut |a, b| a.as_slice().cmp(b.as_slice()));
        assert_eq!(v, want);
    }

    #[test]
    fn sort_idx_sorts_arbitrary_indexes() {
        // `sort_idx` orders the given index values, not positions.
        let keys = [30i64, 10, 20, 10, 0];
        let mut v = [4usize, 1, 3, 0, 2];
        sort_idx(&mut v, &mut |a, b| keys[a].cmp(&keys[b]));
        assert_eq!(v, [4, 1, 3, 2, 0]);
    }

    #[test]
    fn avec_drops_each_element_once() {
        use alloc::rc::Rc;
        let r = Rc::new(());
        let fill = |n: usize| -> AVec<Rc<()>> { (0..n).map(|_| r.clone()).collect() };
        // Dropped whole, after growing past its first allocation.
        let mut v = fill(3);
        for _ in 0..40 {
            v.push(r.clone());
        }
        assert_eq!(Rc::strong_count(&r), 44);
        let c = v.clone();
        assert_eq!(Rc::strong_count(&r), 87);
        drop(v);
        assert_eq!(Rc::strong_count(&r), 44);
        // Moved into an iterator, read to its end or not.
        let mut it = c.into_iter();
        assert!(it.next().is_some());
        assert_eq!(Rc::strong_count(&r), 43);
        drop(it);
        assert_eq!(fill(5).into_iter().count(), 5);
        assert_eq!(Rc::strong_count(&r), 1);
        // Shortened, sorted, and nested.
        let mut v = fill(8);
        v.truncate(6);
        v.remove_front(2);
        assert!(v.pop().is_some());
        sort_by(v.as_mut_slice(), &mut |_, _| core::cmp::Ordering::Greater);
        let mut outer: AVec<AVec<Rc<()>>> = AVec::new();
        outer.push(v);
        outer.push(fill(2));
        assert_eq!(Rc::strong_count(&r), 6);
        drop(outer);
        assert_eq!(Rc::strong_count(&r), 1);
        // No allocation to free: no capacity, or elements of no size.
        drop(AVec::<u64>::with_capacity(0));
        let mut z: AVec<()> = AVec::new();
        z.push(());
        sort_by(z.as_mut_slice(), &mut |_, _| core::cmp::Ordering::Equal);
        assert_eq!(z.len(), 1);
    }

    /// `AVec::replace_range`.
    type Replace<T> = fn(&mut AVec<T>, usize, usize, &[T]);

    /// `steps` random operations on an `AVec` and a `Vec`, which must
    /// agree after each. `make` gives the elements, `replace` is
    /// `replace_range` where they are `Copy`.
    fn like_vec<T: Clone + PartialEq + core::fmt::Debug>(
        seed: u64,
        steps: usize,
        make: &dyn Fn(usize) -> T,
        replace: Option<Replace<T>>,
    ) {
        let mut r = Rng(seed);
        let (mut a, mut v): (AVec<T>, Vec<T>) = (AVec::new(), Vec::new());
        for step in 0..steps {
            let n = v.len();
            let (at, k) = (r.below(n as u64 + 2) as usize, r.below(4) as usize);
            let some: Vec<T> = (0..k).map(|i| make(step * 4 + i)).collect();
            match r.below(12) {
                0..=2 => {
                    a.push(make(step));
                    v.push(make(step));
                }
                3 => assert_eq!(a.pop(), v.pop()),
                4 => {
                    a.insert_at(at, make(step));
                    v.insert(at.min(n), make(step));
                }
                5 => {
                    let gone = (at < n).then(|| v.remove(at));
                    assert_eq!(a.remove_at(at), gone);
                }
                6 => {
                    a.truncate(n.saturating_sub(k));
                    v.truncate(n.saturating_sub(k));
                }
                7 => {
                    a.extend_cloned(&some);
                    v.extend_from_slice(&some);
                }
                8 => {
                    let rest = a.split_off(at);
                    assert_eq!(rest.as_slice(), v.split_off(at.min(n)).as_slice());
                    if k > 0 {
                        v.extend_from_slice(rest.as_slice());
                        a.append(rest);
                    }
                }
                9 => {
                    a.remove_front(k);
                    v.drain(..k.min(n));
                }
                10 => {
                    if let Some(f) = replace {
                        f(&mut a, at, k, &some);
                        let at = at.min(n);
                        v.splice(at..(at + k).min(n), some.iter().cloned());
                    }
                }
                _ => {
                    // By value, from both ends.
                    let mut it = a.clone().into_iter();
                    assert_eq!(it.len(), n);
                    let (x, y) = (it.next(), it.next_back());
                    let mut w = v.clone().into_iter();
                    assert_eq!((x, y), (w.next(), w.next_back()));
                    a = it.collect();
                    v = w.collect();
                }
            }
            assert_eq!(a.as_slice(), v.as_slice());
        }
    }

    #[test]
    fn avec_does_what_vec_does() {
        use alloc::rc::Rc;
        let steps = if cfg!(miri) { 300 } else { 5000 };
        // Elements with a drop, one byte wide, wide with another
        // alignment, and of no size.
        let all: AVec<Rc<usize>> = (0..steps * 4 + 4).map(Rc::new).collect();
        like_vec(1, steps, &|i| all[i].clone(), None);
        assert!(all.iter().all(|x| Rc::strong_count(x) == 1));
        like_vec(2, steps, &|i| i as u8, Some(AVec::replace_range));
        like_vec(
            3,
            steps,
            &|i| (i as u8, i as u64, 7u16),
            Some(AVec::replace_range),
        );
        like_vec(4, steps, &|_| (), Some(AVec::replace_range));
    }

    #[test]
    fn avec_reports_memory_it_cannot_have() {
        let mut v: AVec<u64> = AVec::filled(3, 5);
        for n in [usize::MAX, usize::MAX / 8, isize::MAX as usize / 8] {
            assert!(v.try_reserve(n).is_err());
        }
        assert_eq!(v.as_slice(), [3; 5]);
        assert!(v.try_reserve(100).is_ok());
        v.extend_from_slice(&[4; 100]);
        assert_eq!(v.len(), 105);
        assert_eq!(v.remove_at(usize::MAX), None);
    }

    #[test]
    fn apply_perm_tolerates_a_bad_permutation() {
        // Never produced by `sort_perm`, but a malformed one must
        // neither panic nor loop: out-of-range entries are skipped.
        let mut v = *b"abc";
        let mut p: AVec<usize> = AVec::new();
        for x in [2usize, 9, 0] {
            p.push(x);
        }
        apply_perm(p, &mut |a, b| v.swap(a, b));
        let mut p: AVec<usize> = AVec::new();
        for x in [1usize, 1, 1] {
            p.push(x);
        }
        apply_perm(p, &mut |a, b| v.swap(a, b));
        // Swaps only: still the same three bytes.
        assert!(b"abc".iter().all(|c| v.contains(c)));
        let mut w = *b"xyz";
        let mut p: AVec<usize> = AVec::new();
        for x in [1usize, 2, 0] {
            p.push(x);
        }
        apply_perm(p, &mut |a, b| w.swap(a, b));
        assert_eq!(&w, b"yzx");
    }

    #[test]
    fn sort_survives_an_inconsistent_comparator() {
        // A comparator that is not an order must not panic, loop or
        // lose elements: the result is still a permutation.
        for n in [5usize, 13, 40, 300] {
            let mut flip = Rng(n as u64 + 1);
            let p = sort_perm(n, &mut |_, _| match flip.below(3) {
                0 => core::cmp::Ordering::Less,
                1 => core::cmp::Ordering::Equal,
                _ => core::cmp::Ordering::Greater,
            });
            let mut seen: Vec<bool> = (0..n).map(|_| false).collect();
            for &i in p.iter() {
                assert!(!seen[i], "index {i} twice");
                seen[i] = true;
            }
            assert_eq!(p.len(), n);
        }
    }
}
