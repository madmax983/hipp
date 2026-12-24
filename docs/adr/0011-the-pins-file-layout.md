# ADR 0011: hipp writes the pin's file, byte for byte

- **Status:** accepted (2026-12-22), in v0.17
- **Context:** hipp's B-tree code was written against the file *format*:
  any tree that SQLite reads was right. Which page a cell landed on was
  then fitted to the pin from the outside, one observed distribution at a
  time (v0.14 deletes, v0.15 inserts), and pages were written whole, in
  key order. The parity audit of 2026-12-22 compared files directly: all
  60 multi-page files differed in bytes and 10 of the 60 in page count.
  Fitting had also grown three code paths (a leaf fast path, a fitted
  split, an in-place index insert) that overlapped. Mark asked for all
  parity to be finished.

## Decision

1. **The page editing and balancing code is a port of `btree.c`, not a
   model of it.** `src/btree/node.rs` holds `freeSpace`, `allocateSpace`,
   `pageFindSlot`, `defragmentPage`, `insertCell`, `dropCell`,
   `rebuildPage` and `editPage`. `src/btree/balance.rs` holds `balance`,
   `balance_deeper`, `balance_quick` and `balance_nonroot`. The bytes a
   page does not use are left as the pin leaves them. The fitted code is
   gone.
2. **Statements touch the trees in the pin's order.** Page numbers and the
   freelist record that order, so it is part of the file: a schema row's
   placeholder before its automatic indexes, a DELETE's walked index after
   its row, a REPLACE that overwrites, `INSERT INTO d SELECT * FROM s` as
   a copy of records (`session/xfer.rs`), an R*Tree's shadow rows one
   statement at a time.
3. **Indexes are built sorted** (`src/btree/load.rs`). The pin spills its
   sorter to temporary files. hipp has no such files, so it keeps the
   smallest entries that fit a budget (64 MiB with `std`, else
   `Config::statement_arena`'s maximum) and reads the table again for the
   next ones. The index is the same however many passes that takes.
4. **The test is equality of files** (`tests/file_layout_v17.rs`): the
   same statements on both engines, then `==` on the bytes.
5. **`tiny` keeps the same cells on the same pages** but not the same bytes
   within a page: it leaves out the freeblock search and the in-place page
   edit, which it would rarely use, to stay within its ratchet.

## Consequences

- Every profile shrinks and bulk writes are faster (STATUS.md), because one
  path replaced several.
- A change to `btree.c` between pins is now a change to port. The function
  names above are the map.
- A page on the freelist may hold other old bytes than the pin's. hipp's
  page cache is small (16 pages by default), so it writes some pages in the
  middle of a statement that the pin only ever changes in memory. With
  `Config::cache_pages` large enough these pages match too. Nothing reads
  them.
