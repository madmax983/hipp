# ADR 0008 — The connection keeps the last error's full message

- **Status:** accepted (2026-12-06), in v0.17 (issue #54)
- **Context:** SQLite's messages name objects: `no such table: t`,
  `UNIQUE constraint failed: t.a`, `table t already exists`. hipp's
  `Error` is a plain value with no strings (SPEC §5.8): `Error::message`
  could only give the text before the name. Three ways to carry the
  name were weighed: put bytes in the error (breaks the string-free
  rule and the `Error` API, and costs every profile), give the error an
  offset into the SQL (works for prepare-time names only; constraint
  failures name schema columns, not SQL text), or keep the full message
  on the connection, as `sqlite3_errmsg()` does. Mark chose the last on
  2026-12-06, with the condition that the tiny profile does not grow.

## Decision

1. **`Connection::error_message()`** (and `Statement::error_message()`)
   returns the full message of the error the last `prepare` / `step`
   returned, or `not an error`. It exists under `sql` (`full` and up).
2. **Raise sites record the message.** A site that knows the name
   records the whole text in the connection's `error::Notes` (through
   the statement arena, `error::named` / `named_err!`, or `Env::notes`)
   and returns the same plain `Error` as before.
3. **A note is only used for an error of its own kind.** `prepare` and
   `step` clear the notes on entry and keep a string-free copy of the
   error they return; the message is the note only when the kinds
   match, else the error's own text. A site that records nothing reads
   as the plain message, never as another object's name.
   `Connection::error_offset` follows the same rule: a site that places
   the name (`named_at`, the pin's `%#T`) records its address, which
   becomes an offset when it lies in the text `prepare` is planning.
4. **Without `sql`, nothing is compiled.** `named_err!` evaluates no
   name, and `prepare` / `step` record at their exits inline (a macro
   that is the identity without `sql`), not through a wrapper future:
   one more level of future nesting overflowed an embassy task's
   layout depth and cost tiny up to 320 B.

## Consequences

- No `Error` API change; code matching on kinds is unaffected.
- Names are added site by site: the unit's STATUS entry lists the sites
  covered and the gaps (dropped schema qualifiers, upsert / REPLACE
  conflicts, STRICT, foreign keys).
- full / max / xl grow by 5.2–5.5 KB for the recording and the
  constraint helpers. Tiny grows only by an
  unrelated correctness fix in the same unit (duplicate column names).

## Amendment (2026-12-22): every message, in `xl`

The gaps above are closed under a new leaf, **`error_text`** (implies
`sql`). Naming every site measured about 49 KB, past what `full` and `max`
have left, so the leaf is in `xl` (ADR 0004). The decision is unchanged:
errors carry no strings, and a note speaks only for an error of its own
kind.

- `says!(arena, Kind, "text {}", Nm(name))` raises `Kind` and notes the
  text. Without the leaf it is the plain error, and its arguments are not
  evaluated. `on_err!` adds to an error on its way out, and is its operand
  without the leaf.
- A message about a schema object's own text is put around the inner one
  (`Notes::within`: `error in view v after rename: ...`), which then has no
  offset, as on the pin.
- A statement routed to the TEMP or an attached database runs there as a
  text of its own. `Notes::set_outer` gives the caller's text while it
  prepares, so offsets are the caller's.
- An error whose enum is string-free by design (the FTS5 configuration and
  query parsers) is read a second time to word it (`config::fault`,
  `Expr::fault`), only after it failed.
