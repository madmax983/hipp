# Performance baselines

Deterministic instruction counts (valgrind --tool=callgrind, release +
debuginfo) from `examples/bolt_workload`. Reproduce:

    CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_workload
    valgrind --tool=callgrind --callgrind-out-file=cg.out target/release/examples/bolt_workload N
    callgrind_annotate --inclusive=yes cg.out

## join_rows nested-loop join (baseline at ecf225b)

| n    | total Ir       | join_rows inclusive Ir |
|------|----------------|------------------------|
| 500  | 1,621,576,341  | 631,232,295 (38.9%)    |
| 1000 | 5,072,335,510  | 2,500,305,421 (49.3%)  |
| 2000 | 16,771,502,721 | 9,993,981,984 (59.6%)  |

At n=1000 malloc/free/realloc account for ~40% of all instructions; 18.6%
of the total is Vec allocation/growth inside `join_rows` (it clones the
accumulator row for every outer x inner pair).

## index_insert descent/leaf scan (baseline at 2d6f730)

Linear scan decodes every cell on the descent path (copy + assemble +
decode into owned values: several allocations per cell).

| n    | total Ir      | index_insert inclusive Ir |
|------|---------------|---------------------------|
| 500  | 1,197,934,791 | 553,198,487 (46.2%)       |
| 1000 | 3,371,808,347 | 1,334,609,167 (39.6%)     |
| 2000 | 9,811,562,547 | 2,846,547,273 (29.0%)     |

### After: binary search over sorted cells in index_insert

| n    | total Ir      | Δ total | index_insert Ir | Δ index_insert |
|------|---------------|---------|-----------------|----------------|
| 500  | 975,531,342   | -18.6%  | 330,646,286     | -40.2%         |
| 1000 | 2,822,970,068 | -16.3%  | 785,336,396     | -41.2%         |
| 2000 | 8,629,951,563 | -12.0%  | 1,665,455,821   | -41.5%         |

## index_insert leaf merge clones (baseline at dddcf9d)

`index_insert` parses every leaf cell into an owned `IndexCell` (one
heap copy each) and then `clone()`s each again while merging in the new
cell, although the parsed leaf cells are never used afterwards.

| n    | total Ir      | index_insert inclusive Ir |
|------|---------------|---------------------------|
| 1000 | 2,745,910,617 | 826,540,662 (30.1%)       |

### After: reuse the parsed leaf cells vector (insert in place)

| n    | total before  | total after   | Δ total |
|------|---------------|---------------|---------|
| 500  | 931,842,438   | 818,053,256   | -12.2%  |
| 1000 | 2,745,910,617 | 2,470,276,502 | -10.0%  |
| 2000 | 8,674,819,320 | 8,022,700,508 | -7.5%   |

Full no_std size gate: 256,353 B (ratchet 256,465 B); tiny unchanged at 81,680 B.

## IndexCursor::seek_found decodes every cell on the descent (baseline at da5922d)

`seek_found` copies each page on the root-to-leaf path and decodes
every cell into an owned `IndexEntry` (several allocations per cell),
then binary-searches the decoded entries: O(cells per page) work and
allocations per level for an O(log) search. The join probe
(`SELECT t.id FROM t JOIN u ON u.t_id = t.id`) and index point lookups
go through it once per outer row.

| n    | total Ir      | seek_found inclusive Ir |
|------|---------------|-------------------------|
| 500  | 948,492,506   | 368,768,027 (38.9%)     |
| 1000 | 2,365,103,763 | 1,036,197,347 (43.8%)   |
| 2000 | 5,255,054,649 | 2,125,990,952 (40.5%)   |

### After: lazy per-page entries in IndexCursor (decode only visited cells)

Cursor frames keep the page image and decode a cell on first use
(binary search visits O(log cells) per page; iteration decodes what it
yields). Workload output (checksum) is identical before/after.

| n    | total before  | total after   | Δ total | seek_found before | seek_found after |
|------|---------------|---------------|---------|-------------------|------------------|
| 500  | 948,492,506   | 551,845,699   | -41.8%  | 368,768,027       | 17,216,698 (3.1%)  |
| 1000 | 2,365,103,763 | 1,267,512,629 | -46.4%  | 1,036,197,347     | 38,821,008 (3.1%)  |
| 2000 | 5,255,054,649 | 2,895,279,141 | -44.9%  | 2,125,990,952     | 85,679,128 (3.0%)  |

Size gates: tiny unchanged (`indexes` not in tiny); full 500,200 -> 500,944 B
(+744), max 815,792 -> 816,576 B (+784); ratchets raised by those amounts
(each well under `justify_over`).

## index_insert_core parses every cell of every page on the descent (baseline at 8d78815)

`index_insert_core` (every index entry written: INSERT index maintenance
and CREATE INDEX) turns each interior page on the descent and the leaf
into owned `IndexCell`s (`index_leaf_cells` / `index_interior_cells`: one
heap copy per cell) although the binary search visits O(log cells) of
them, then rebuilds the whole leaf image from those copies.

| n    | total Ir      |
|------|---------------|
| 500  | 531,491,467   |
| 1000 | 1,221,031,532 |
| 2000 | 2,791,295,949 |

n=1000 profile: `index_insert` inclusive 552,561,282 (45.25%) of which
`index_leaf_cells` 250,165,910 (20.49%). malloc/free (self) ~45% of all
instructions. `valgrind --tool=dhat` (n=1000): 1,885,182 blocks,
321,242,993 bytes total.

Reproduce dhat: `valgrind --tool=dhat target/release/examples/bolt_workload 1000`

### After: search only the visited cells, rebuild the leaf from page bytes

`index_search_raw` parses just the cells the binary search visits (every
cell's layout is still validated, allocation-free); a leaf that still fits
is rewritten by `write_index_leaf_inserted`, copying cell bytes straight
from the page image. A leaf that overflows falls back to the old
parse-everything path. Workload checksums identical; a 5 MB index-heavy
database (512 B pages, overflow keys, DESC/UNIQUE/NOCASE indexes,
deletes/updates) is byte-identical (sha256) before/after.

| n    | total before  | total after   | Δ total |
|------|---------------|---------------|---------|
| 500  | 531,491,467   | 412,739,173   | -22.3%  |
| 1000 | 1,221,031,532 | 935,461,204   | -23.4%  |
| 2000 | 2,791,295,949 | 2,136,959,519 | -23.4%  |

n=1000: index_insert inclusive 552,561,282 -> 266,949,278 (-51.7%);
dhat 1,885,182 -> 1,289,425 blocks (-31.6%), 321,242,993 -> 201,527,480
bytes (-37.3%).

Size gates: tiny unchanged (76,960); full +872 B, max +984 B, xl +976 B;
ratchets raised by those amounts (each well under `justify_over`).

## parse_real big-integer conversion (baseline at 7cfaf1e)

`bolt_workload 1000` (callgrind, release + debuginfo). The workload's
2n INSERT statements carry `{i}.5` REAL literals; each one goes through
`int_pow10_to_f64`'s big-integer division although the value is exactly
representable (mantissa < 2^53, |exp10| <= 22).

| n    | total Ir    | parse_real inclusive Ir |
|------|-------------|-------------------------|
| 1000 | 937,058,403 | 70,732,757 (7.55%)      |

### After: Clinger exact fast path in `int_pow10_to_f64`

| n    | total Ir    | parse_real inclusive Ir | Δ total |
|------|-------------|-------------------------|---------|
| 500  | 378,111,682 | n/a                     | n/a     |
| 1000 | 866,107,908 | 1,333,026 (0.15%)       | -7.57%  |
| 2000 | 1,993,289,422 | n/a                   | n/a     |

## btree_insert (table leaf) parse-all-and-clone (baseline at 10b5549)

`bolt_workload` (callgrind, release + debuginfo). Every table INSERT
parses all cells of the target leaf into owned `LeafCell`s (`leaf_cells`),
clones them all into a merged list, and rebuilds the page from that list
(`build_leaf_image`), although only one cell is added and the leaf nearly
always still fits.

| n    | total Ir      |
|------|---------------|
| 500  | 378,136,050   |
| 1000 | 866,107,919   |
| 2000 | 1,993,376,790 |

n=1000 profile: `btree_insert` inclusive 203,601,500 (23.51%) of which
`leaf_cells` 97,076,273 (11.21%) and `build_leaf_image` 90,835,172 (10.49%).
malloc+free (self) ~35% of all instructions. dhat (n=1000): 1,041,475
blocks, 198,910,292 bytes total.

Reproduce: `valgrind --tool=callgrind target/release/examples/bolt_workload 1000`;
dhat: `valgrind --tool=dhat target/release/examples/bolt_workload 1000`

### After: insert into the leaf image without parsing/cloning every cell

`btree_insert` validates the leaf with `leaf_cells_meta` (no per-cell
allocation) and, when the leaf still fits, builds the new page image
straight from the page bytes (`build_leaf_image_inserted`). Only a leaf
that overflows re-parses with `leaf_cells` and takes the old split path.
Workload checksum identical (657610); the test suite's pass/fail set is
identical before/after (950 tests; the 823 failures are the absent
`sqlite3` oracle, same on the baseline commit).

| n    | total before  | total after   | Δ total |
|------|---------------|---------------|---------|
| 500  | 378,136,050   | 268,236,272   | -29.1%  |
| 1000 | 866,107,919   | 626,660,907   | -27.6%  |
| 2000 | 1,993,376,790 | 1,526,832,320 | -23.4%  |

dhat (n=1000): 1,041,475 -> 535,229 blocks (-48.6%); 198,910,292 ->
143,513,712 bytes (-27.8%).

Size gates: tiny +828 B, full +776 B, max +752 B, xl +744 B; ratchets
raised by those amounts (each well under `justify_over`).

## index_insert validates every leaf cell twice (baseline at 0e4687f)

`bolt_workload` (callgrind, release + debuginfo). In the common case
(the new cell fits), `index_insert_core` computes every leaf cell's
layout in `index_search_raw` (to validate the page and sum the cell
lengths) and then again in `write_index_leaf_inserted` (to copy each
cell into the new image): `index_cell_layout` runs ~2x per cell.

| n    | total Ir      |
|------|---------------|
| 500  | 268,235,071   |
| 1000 | 626,649,402   |
| 2000 | 1,526,801,879 |

n=1000 profile: `index_insert_core` inclusive 265,845,678 (42.42%);
`index_cell_layout` inclusive 99,904,355 (15.94%), of which
48,768,787 (7.78%, 566,692 calls) from `index_search_raw` and
48,094,812 (7.67%, 559,242 calls) from `write_index_leaf_inserted`
(inlined into `index_insert_core`). dhat (n=1000): 535,229 blocks,
143,513,712 bytes.

Reproduce: `valgrind --tool=callgrind target/release/examples/bolt_workload 1000`;
dhat: `valgrind --tool=dhat target/release/examples/bolt_workload 1000`

### After: reuse the leaf's validated cell spans

`index_search_raw` keeps each cell's `(offset, on-page length)` (as
`u16`s, reserved once per page) while it validates the page, and
`write_index_leaf_inserted` copies the cells from those spans instead
of laying every cell out again. Workload checksums identical; an
index-heavy file (DESC / UNIQUE NOCASE / multi-column indexes, keys
with overflow, deletes, updates, a late CREATE INDEX, INSERT ...
SELECT, a WITHOUT ROWID table with a secondary index) at 512 B and
4096 B pages is byte-identical (cmp) before/after. Test pass/fail set
identical (1002 tests; failures are the absent `sqlite3` oracle).

| n    | total before  | total after   | Δ total |
|------|---------------|---------------|---------|
| 500  | 268,235,071   | 250,102,694   | -6.76%  |
| 1000 | 626,649,402   | 582,822,372   | -6.99%  |
| 2000 | 1,526,801,879 | 1,425,425,432 | -6.64%  |

n=1000: `index_insert_core` inclusive 265,845,678 -> 221,704,757
(-16.6%); `index_cell_layout` inclusive 99,904,355 -> 51,809,543
(-48.1%). dhat (n=1000): 535,229 -> 538,328 blocks (+0.58%, one
span buffer per index insert), 143,513,712 -> 145,792,820 bytes
(+1.59%); peak (t-gmax) unchanged at 852,156 B. Storing the spans as
`usize` pairs measured -7.69% Ir but +6.35% bytes; `u16` was kept.

Size gates: tiny unchanged; full +184 B, max +24 B, xl +40 B;
ratchets raised by those amounts (each well under `justify_over`).

## vec_zeroed builds page images a byte at a time (baseline at c261574)

`bolt_workload` (callgrind, release + debuginfo). `vec_zeroed(n)`, the
zeroed buffer behind every page image `build_leaf_image`,
`build_leaf_image_inserted`, `build_interior_image` and
`build_index_image` start from, pushes `n` zero bytes one by one into
an empty `AVec`: ~4 instructions of capacity check per byte plus ~10
`RawVec<u8>::grow_one` reallocations (8 -> 4096 B) per page.

| n    | total Ir      |
|------|---------------|
| 500  | 249,920,143   |
| 1000 | 582,896,114   |
| 2000 | 1,425,375,525 |

n=1000 profile: `build_leaf_image_inserted` (the table-INSERT fast
path, 1,996 calls) inclusive 88,174,993 (15.13%), ~44.2k Ir per call
for a 4096 B page; its inlined `Vec::push` loop 42,146,318 (7.23%)
inclusive, and 19,960 `grow_one` calls (10 per image) costing
9,383,974 (1.61%). dhat (n=1000): 538,328 blocks, 145,799,068 bytes;
t-gmax 852,164 B.

Reproduce: `valgrind --tool=callgrind target/release/examples/bolt_workload 1000`;
dhat: `valgrind --tool=dhat target/release/examples/bolt_workload 1000`

### After: one zeroed allocation per page image

`vec_zeroed(n)` is `AVec::filled(0, n)` (a new `AVec` constructor in
`arena.rs` over `vec![v; n]`), so each page image is one zeroed
allocation instead of `n` pushes and ~10 regrowths. Every image
builder that calls it benefits; the workload exercises the table
INSERT fast path. Workload checksum identical (657610). Test pass/fail
set identical before/after (1022 tests; the 893 failures are the
absent `sqlite3` oracle, `expect("oracle runs")`, same on the
baseline commit).

| n    | total before  | total after   | Δ total |
|------|---------------|---------------|---------|
| 500  | 249,920,143   | 215,916,996   | -13.6%  |
| 1000 | 582,896,114   | 511,583,798   | -12.2%  |
| 2000 | 1,425,375,525 | 1,276,264,443 | -10.5%  |

n=1000: `build_leaf_image_inserted` inclusive 88,174,993 ->
22,614,443 (-74.4%; 44.2k -> 11.3k Ir per call). dhat (n=1000):
538,328 -> 519,770 blocks (-3.4%), 145,799,068 -> 137,369,612 bytes
(-5.8%); t-gmax unchanged at 852,164 B.

Size gates: tiny -48 B, full -48 B, max -40 B, xl -32 B; ratchets
lowered by those amounts.

## index_search_raw lays every leaf cell out out-of-line (baseline at 1bde36f)

`bolt_workload` (callgrind, release + debuginfo). On every index
insert, `index_search_raw` walks all cells of the target page to
validate them, sum their lengths and record their spans, calling the
general `index_cell_layout` (an out-of-line call returning a
`Result<IndexCellLayout>` through memory, plus an out-of-line
`decode_varint` and `index_local`) for each one, although nearly every
index cell is a 1-byte payload-length varint with no overflow.

| n    | total Ir      |
|------|---------------|
| 500  | 215,947,232   |
| 1000 | 512,085,990   |
| 2000 | 1,275,323,631 |

n=1000 profile: `index_insert_core` inclusive 220,249,518 (43.01%);
`index_search_raw` inclusive 126,399,681 (24.68%); `index_cell_layout`
inclusive 51,809,543 (10.12%), of which 48,768,787 (9.52%, 566,692
calls, ~86 Ir per cell) from the walk in `index_search_raw`.
`index_cell_layout` is the top self-cost entry (31,892,921, 6.23%).

Reproduce: `valgrind --tool=callgrind target/release/examples/bolt_workload 1000`

### After: lay out 1-byte-header local cells inline

The validation walk in `index_search_raw` reads the byte after the
cell's child pointer: when it is a 1-byte varint (`< 0x80`) no larger
than X (`index_max_local`, now shared with `index_local`) and the
payload ends on the page, the cell's length is `child + 1 + b`, which
is exactly what `index_cell_layout` would return. Every other cell,
and every error, still goes through `index_cell_layout`, so corrupt
pages fail with the same error as before. Workload checksums identical
(176089 / 657610 / 4083309 at n=500/1000/2000). Test pass/fail set
identical before/after (1157 tests; the 1027 failures are the absent
`sqlite3` oracle, same on the baseline commit).

| n    | total before  | total after   | Δ total |
|------|---------------|---------------|---------|
| 500  | 215,947,232   | 197,576,305   | -8.51%  |
| 1000 | 512,085,990   | 466,197,976   | -8.96%  |
| 2000 | 1,275,323,631 | 1,168,340,905 | -8.39%  |

n=1000: `index_search_raw` inclusive 126,399,681 -> 80,513,948
(-36.3%); `index_insert_core` inclusive 220,249,518 -> 174,363,785
(-20.8%); calls to `index_cell_layout` from the walk 566,692 -> 0
(the 34,896 left come from `parse_index_cell` in the binary search).
No allocation change (the walk allocated nothing before or after).

Size gates: tiny unchanged (no `indexes`); full +104 B, max +88 B,
xl +88 B; ratchets raised by those amounts (each well under
`justify_over`).

## index_search_raw decodes each binary-search probe into owned copies (baseline at 9c007e6)

`bolt_workload` (callgrind, release + debuginfo). Every cell the
binary search in `index_search_raw` visits (17,103 visits over 3,101
pages at n=1000, all from `index_insert_core`: CREATE INDEX and
index maintenance) goes through `parse_index_cell` (a heap copy of the
cell), `index_cell_payload` (a second copy, through
`assemble_payload`'s byte-at-a-time push) and `decode_index_entry` (a
`Value` vector, then an `OwnedValue` vector with a heap copy of every
text / blob field), ~1,890 Ir per visit, to compare one key, although
nearly every index cell is entirely local on the page.

| n    | total Ir      |
|------|---------------|
| 500  | 197,547,305   |
| 1000 | 465,696,010   |
| 2000 | 1,169,278,333 |

n=1000 profile: `index_insert_core` inclusive 174,172,870 (37.40%);
`index_search_raw` inclusive 80,486,203 (17.28%), of which the binary
search's per-probe decode is 32,208,535 (6.92%): `decode_index_entry`
16,761,743 (3.60%), `index_cell_payload` 9,704,854 (2.08%),
`parse_index_cell` 4,026,254 (0.86%), `compare_entries` 1,715,684
(0.37%). dhat (n=1000): 519,770 blocks, 137,369,612 bytes; t-gmax
852,164 B.

Reproduce: `valgrind --tool=callgrind target/release/examples/bolt_workload 1000`;
dhat: `valgrind --tool=dhat target/release/examples/bolt_workload 1000`

### After: compare local probes in place

The binary search lays out the visited cell (`index_cell_layout`) and,
when its payload is entirely local (`local_len == payload_len`),
decodes the record straight from the page image into a reused
borrowed `Value` vector (`decode_index_values_into`, the checks
`decode_index_entry` makes, which now calls it) and compares it with
`compare_entry_values` (`compare_entries` over borrowed fields). A
cell that spills to overflow pages, and every cell of a UTF-16
database (whose records `assemble_payload` transcodes to UTF-8 before
they are compared), takes the old copy + reassemble + owned-decode
path; `tests/utf16_index_insert.rs` pins that (without the UTF-16
guard, `integrity_check` finds rows missing from both indexes). Workload checksums identical (176089 / 657610 /
4083309 at n=500/1000/2000). Test pass/fail set identical
before/after (1033 tests; the 899 failures are the absent `sqlite3`
oracle, same on the baseline commit), plus the 3 new tests passing.

| n    | total before  | total after   | Δ total |
|------|---------------|---------------|---------|
| 500  | 197,547,305   | 186,678,623   | -5.50%  |
| 1000 | 465,696,010   | 440,999,107   | -5.30%  |
| 2000 | 1,169,278,333 | 1,114,283,597 | -4.70%  |

n=1000: `index_search_raw` inclusive 80,486,203 -> 55,806,678
(-30.7%); `index_insert_core` inclusive 174,172,870 -> 149,489,452
(-14.2%); the per-probe compare 32,208,535 -> ~3.4M
(`index_cell_layout` 1,502,183 + `compare_entry_values` 1,655,487
plus the inlined record decode). dhat (n=1000): 519,770 -> 437,354
blocks (-15.86%), 137,369,612 -> 133,470,749 bytes (-2.84%); t-gmax
unchanged at 852,164 B.

Size gates: tiny unchanged (no `indexes`); full +288 B, max +464 B,
xl +472 B; ratchets raised by those amounts (each well under
`justify_over`).

## leaf_cells_meta grows its cell table one regrowth at a time (baseline at b0c69c5)

`bolt_workload` (callgrind, release + debuginfo; dhat). Every table
INSERT validates the target leaf with `leaf_cells_meta`, which pushes
one 56-byte `CellMeta` per cell into an `AVec::new()`: a leaf of ~124
cells regrows 4 -> 8 -> ... -> 128 (6 reallocations, each copying the
table so far), and dhat counts every one of those blocks' bytes.

| n    | total Ir      |
|------|---------------|
| 500  | 187,442,516   |
| 1000 | 440,999,108   |
| 2000 | 1,114,110,743 |

n=1000 profile: `btree_insert` inclusive 69,096,129 (15.67%);
`leaf_cells_meta` inclusive 36,477,188 (8.27%; 2,004 calls from
`btree_insert`, 249,028 cells, ~146 Ir per cell), of which the cell
table's regrowth (`grow_one` -> `finish_grow`, 12,035 calls) is
~6.1M (1.38%). dhat (n=1000): 437,354 blocks, 133,470,797 bytes;
t-gmax 852,164 B.

Reproduce: `valgrind --tool=callgrind target/release/examples/bolt_workload 1000`;
dhat: `valgrind --tool=dhat target/release/examples/bolt_workload 1000`

### After: reserve the cell table once

`leaf_cells_meta` reserves `min(ncell, pointers that fit on the page)`
entries up front, so the table is one allocation and a corrupt `ncell`
reserves no more than the loop could have pushed. Every caller
benefits (table INSERT, the scan cache, row rewrites); the workload
exercises table INSERT. Workload checksums identical (176089 / 657610
/ 4083309 at n=500/1000/2000). Test pass/fail set identical
before/after (1036 tests; the 899 failures are the absent `sqlite3`
oracle, same on the baseline commit).

| n    | total before  | total after   | Δ total |
|------|---------------|---------------|---------|
| 500  | 187,442,516   | 184,216,372   | -1.72%  |
| 1000 | 440,999,108   | 435,412,115   | -1.27%  |
| 2000 | 1,114,110,743 | 1,099,772,573 | -1.29%  |

dhat (n=1000): 133,470,797 -> 106,515,532 bytes (**-20.2%**);
437,354 -> 427,368 blocks (-2.28%); t-gmax unchanged at 852,164 B.
n=1000: `leaf_cells_meta` inclusive 36,477,188 -> 30,218,092
(-17.2%); `btree_insert` inclusive 69,096,129 -> 63,178,295. The
gate cleared is allocation bytes (>= 10%); the instruction delta is
below the 5% floor and is not claimed as the win.

Negative result, not shipped: decoding the 1- and 2-byte varints
(payload length, rowid) inline in `leaf_cells_meta` on top of the
reservation brings n=1000 to 428,109,167 Ir (a further -1.68%;
`leaf_cells_meta` inclusive 22,488,993). Below the floor on its own.

Size gates: tiny +24 B, full +16 B, max +16 B, xl +16 B; ratchets
raised by those amounts (each well under `justify_over`).

## prepare lexes every statement three times (baseline at 53303df)

`bolt_workload` (callgrind, release + debuginfo; dhat). Every
`Connection::prepare` lexes the statement text once in
`route_attach` (attached-database routing), once in `route` (TEMP
routing), and once more in `parse_params` (the parse itself): 3
`lex_inner` calls per prepare (7,230 at n=1000 for 2,410 prepares).
The two routing lexes only read the tokens to decide the statement
stays on main; the parse lexes the same bytes again.

| n    | total Ir      | prepare inclusive Ir   | lex_inner inclusive Ir |
|------|---------------|------------------------|------------------------|
| 500  | 183,768,300   | 47,175,161 (25.67%)    | 12,882,265 (7.01%)     |
| 1000 | 435,845,467   | 94,235,444 (21.62%)    | 25,921,167 (5.95%)     |
| 2000 | 1,100,189,123 | 191,555,872 (17.41%)   | 54,504,500 (4.95%)     |

n=1000: `lex_inner` called from `route_attach` 8,887,954, `route`
8,526,274, `parse_params` 8,327,492 (2,410 calls each). dhat
(n=1000): 427,368 blocks, 106,515,485 bytes; t-gmax 852,164 B.

Reproduce: `valgrind --tool=callgrind target/release/examples/bolt_workload 1000`;
`callgrind_annotate --inclusive=yes cg.out | grep -E 'prepare::\{closure#0\} \[|lex_inner'`;
dhat: `valgrind --tool=dhat target/release/examples/bolt_workload 1000`

### After: lex once in prepare

`prepare` lexes the statement once (`parser::lex_statement`: the
tokens and the parameter table `parse_params` would build), hands
the tokens to `route_attach` and `route` (which now take
`Option<&[Token]>`; `None` is the old "the lex failed" path), and,
when the statement stays on main as written (no `MainAs` rewrite),
hands the same tokens to `parse_params_lexed` — the length check,
then the lex error if there was one, then the parse, in the order
`parse_params` reports them. Routers that rewrite the text
(TEMP / attached statements) still lex the rewrite themselves.
Workload checksums identical (176089 / 657610 / 4083309). Test
pass/fail set identical before/after (1165 tests; the 1027
failures are the absent `sqlite3` oracle, same on the baseline
commit); 61 TEMP / ATTACH / parameter / lex-error / parse-error
statements give byte-identical `hipp` CLI output on both commits.

| n    | total before  | total after   | Δ total | prepare before | prepare after | Δ prepare |
|------|---------------|---------------|---------|----------------|---------------|-----------|
| 500  | 183,768,300   | 174,965,156   | -4.79%  | 47,175,161     | 38,558,319    | -18.27%   |
| 1000 | 435,845,467   | 417,555,413   | -4.20%  | 94,235,444     | 76,553,223    | -18.76%   |
| 2000 | 1,100,189,123 | 1,063,193,605 | -3.36%  | 191,555,872    | 154,355,839   | -19.42%   |

`lex_inner` inclusive: 12,882,265 -> 4,677,398 / 25,921,167 ->
9,136,892 / 54,504,500 -> 18,551,678 (-64% to -66%; one call per
prepare instead of three). dhat (n=1000): 427,368 -> 408,906 blocks
(-4.32%), 106,515,485 -> 103,243,613 bytes (-3.07%); t-gmax
unchanged at 852,164 B. The gate cleared is the prepare path (21.6%
of the workload at n=1000) at -18.8%; the whole-workload delta is
below 5% and not claimed as the win.

Size gates: tiny unchanged; full +640 B, max +448 B, xl +600 B;
ratchets raised by those amounts (each well under `justify_over`).

### Re-measured on main at 8ce2df6 (after PRs #33 / #35)

Main now lexes from the arena copy of the text and rewinds the
statement arena past the routers' token copies (`mark`). The shared
lex sits before `mark`, so the rewinds keep its tokens and handles.
Workload checksums identical (176089 / 657610 / 4083309).

| n    | main total    | merged total  | Δ total | main prepare | merged prepare | Δ prepare |
|------|---------------|---------------|---------|--------------|----------------|-----------|
| 500  | 183,157,068   | 175,063,936   | -4.42%  | 47,747,141   | 39,338,652     | -17.61%   |
| 1000 | 433,774,893   | 417,604,509   | -3.73%  | 95,097,022   | 78,228,635     | -17.74%   |
| 2000 | 1,097,949,736 | 1,063,272,983 | -3.16%  | 193,616,622  | 157,639,394    | -18.58%   |

n=1000: `lex_inner` inclusive 23,671,745 -> 8,527,423 (-63.98%).
dhat (n=1000): 429,827 -> 411,365 blocks (-4.30%), 106,617,844 ->
103,345,965 bytes (-3.07%); t-gmax unchanged at 853,148 B.

Size gates on that base: tiny unchanged; full +400 B, max +632 B,
xl +632 B; ratchets set to the measured figures.

## index leaf balance clones every gathered cell ~5 times (baseline at 450a1a7)

`bolt_workload` (callgrind, release + debuginfo; dhat). When an index
leaf overflows (CREATE INDEX over 1000+ rows: `t_g` keys land
mid-tree), `ins_balance_index_leaf_window` gathers the window's
cells and copies each one (its own heap `bytes`) repeatedly: the
trigger leaf's preset list is cloned, every gathered cell is cloned
into `all`, `index_min_pages_ins` runs the greedy partition (cloning
every cell) only to count its pages, `partition_index_ins`'s
`distribute_insert` clones every cell into groups, and each group is
then cloned again. The page count and every capacity check depend
only on cell lengths.

| n    | total Ir      | leaf balance inclusive Ir | calls | dhat blocks | under leaf balance |
|------|---------------|---------------------------|-------|-------------|--------------------|
| 500  | 175,293,229   | 0                         | 0     | 164,546     | 0                  |
| 1000 | 417,936,209   | 26,875,004 (6.43%)        | 12    | 411,769     | 53,064 (12.89%)    |
| 2000 | 1,064,276,249 | 176,896,238 (16.62%)      | 56    | 1,171,020   | 341,564 (29.17%)   |

n=2000: `partition_index_ins` 49,250,091 (4.63%), `index_min_pages_ins`
32,038,647 (3.01%). dhat bytes: 44,035,063 / 104,120,517 / 262,975,768;
t-gmax 483,169 / 854,068 / 1,623,372 B.

Reproduce: `valgrind --tool=callgrind target/release/examples/bolt_workload 2000`;
`callgrind_annotate --inclusive=yes cg.out | grep ins_balance_index_leaf_window`;
dhat: `valgrind --tool=dhat target/release/examples/bolt_workload 2000`

### After: plan the partition from weights, move each cell once

`partition_index_ins`, its greedy fallback and `index_min_pages_ins`
compute the page / divider role of every item from the cells'
weights (`bytes.len() + 2`) alone, then move the gathered cells
into place once (`apply_index_plan`); `partition_index_ins` takes the
cells by value. The window gathers (leaf and interior) move the
loaded cells and the trigger's preset instead of cloning them (the
preset is still cloned if its page recurred in the window). The
partition rules and capacity checks are unchanged. Workload checksums
identical (176089 / 657610 / 4083309); an index-heavy script (DESC /
UNIQUE / NOCASE multi-column indexes, 900-byte overflow keys,
deletes, updates, a WITHOUT ROWID table with a secondary index, a
late CREATE INDEX, INSERT ... SELECT; 6,000+ rows) writes
byte-identical database files (cmp) at 512 B and 4096 B pages, and
`PRAGMA integrity_check` is ok on both.

| n    | total before  | total after   | Δ total | leaf balance before | leaf balance after | Δ balance |
|------|---------------|---------------|---------|---------------------|--------------------|-----------|
| 500  | 175,293,229   | 175,148,361   | -0.08%  | 0                   | 0                  | n/a       |
| 1000 | 417,936,209   | 397,504,007   | -4.89%  | 26,875,004          | 7,145,333          | -73.4%    |
| 2000 | 1,064,276,249 | 933,976,949   | -12.24% | 176,896,238         | 49,390,132         | -72.1%    |

dhat blocks: 164,546 -> 162,720 (-1.11%) / 411,769 -> 362,955
(**-11.85%**) / 1,171,020 -> 874,766 (**-25.30%**); bytes 44,035,063
-> 43,969,549 / 104,120,517 -> 101,598,408 (-2.42%) / 262,975,768 ->
246,747,587 (-6.17%); t-gmax unchanged (483,169 / 854,068 / 1,623,372 B).

Size gates: tiny unchanged; full +592 B, max +544 B, xl +544 B;
ratchets raised by those amounts (each well under `justify_over`).

## index-entry decode copies on the read path (baseline at 3387927)

`bolt_workload` (callgrind, release + debuginfo; dhat). Every index
entry an `IndexCursor` yields (`next_entry`: the `COUNT(*) WHERE g =
?` scans, the join's `u_t` probes) is decoded by `LazyPage::fill`
with three heap copies of the cell before a value is read --
`parse_index_cell` copies the cell image, `index_cell_payload`
copies its local part, `assemble_payload` copies that again (one
byte at a time) -- then cached in the page's slot and cloned out
(`next_entry`'s `.clone()`; the slot is never read again on a
scan). Underneath, every `decode_record_into` (all record decodes,
not only index entries) collects the header's serial types into a
temporary heap list (`serials`) before walking the body.

| n    | total Ir    | dhat blocks | dhat bytes  | t-gmax      |
|------|-------------|-------------|-------------|-------------|
| 500  | 175,161,140 | 162,720     | 43,969,516  | 483,169 B   |
| 1000 | 397,647,237 | 362,955     | 101,598,375 | 854,068 B   |
| 2000 | 933,981,509 | 874,766     | 246,747,554 | 1,623,372 B |

n=2000: `IndexCursor::next_entry` inclusive 51,838,641 Ir (5.55%),
`LazyPage::entry` 52,327,670 (5.60%, seeks included),
`decode_record_into` 43,908,303 (4.70%). dhat blocks: the `serials`
list (record.rs:271) 76,391 (8.73%), `next_entry`'s clone 18,441
(2.11%), and per filled slot (21,528) one block each for the cell
copy, the local copy and the assembled payload (~7.4%).

Both binaries are run from one path (`./bw`) in one session:
callgrind's count moves ~0.1% with the binary's path.

Reproduce: `CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_workload`;
`cp target/release/examples/bolt_workload bw`;
`valgrind --tool=callgrind --callgrind-out-file=cg.out ./bw 2000`;
`callgrind_annotate --inclusive=yes cg.out | grep -E 'next_entry|decode_record_into'`;
`valgrind --tool=dhat ./bw 2000`

### After: decode in place, take instead of clone, no serials list

`LazyPage::decode` reads a cell whose payload is all on the page
straight from the page image (`index_cell_layout`, then
`decode_index_entry` over the borrowed local bytes, as
`index_search_raw` compares it); a cell that spills to overflow
pages, and every cell of a UTF-16 database, keeps the
`parse_index_cell` / `index_cell_payload` path. `next_entry` takes
the entry (`take_entry`: the decode a seek cached, or a fresh one
left uncached) instead of cloning the slot. `decode_record_into`
counts and checks the serial types in the same first pass, then
reads them again from the header for the body instead of from a
heap list. Workload checksums identical (176089 / 657610 / 4083309);
an index-heavy script (overflow keys up to 1.4 KB, DESC / NOCASE /
multi-column indexes, a WITHOUT ROWID table with a secondary index,
ALTER TABLE ADD COLUMN, deletes, updates, joins, min / max) prints
byte-identical results at UTF-8, UTF-16le and UTF-16be, and
`PRAGMA integrity_check` is ok.

| n    | total before | total after | Δ total | dhat blocks before | after   | Δ blocks    |
|------|--------------|-------------|---------|--------------------|---------|-------------|
| 500  | 175,161,140  | 169,833,321 | -3.04%  | 162,720            | 140,544 | **-13.63%** |
| 1000 | 397,647,237  | 384,541,960 | -3.30%  | 362,955            | 306,207 | **-15.63%** |
| 2000 | 933,981,509  | 893,806,518 | -4.30%  | 874,766            | 715,350 | **-18.22%** |

n=2000: `next_entry` inclusive 51,838,641 -> 27,433,220 (-47.1%);
`decode_record_into` 43,908,303 -> 30,771,218 (-29.9%). dhat bytes
-1.31% / -1.44% / -1.61%; t-gmax +40 B (483,209 / 854,108 /
1,623,412 B).

Ablation at n=2000 (each part alone; run from the build path, base
934,279,328 Ir / 874,766 blocks): the cursor path alone 906,631,225
Ir (-2.96%), 791,741 blocks (-9.49%); the serials list alone
920,472,065 Ir (-1.48%), 798,375 blocks (-8.73%). Neither clears the
allocation floor alone; together they remove the decode chain's
temporary blocks. A third candidate, bulk copies in
place of byte-at-a-time `push` loops (`copy_vec`,
`assemble_payload_into`, `OwnedValue::from_value`, `encode_with`),
measured -1.97% Ir and -3.31% blocks: below the floor, not included.

Size gates: tiny +24 B, full +344 B, max +272 B, xl +272 B;
ratchets raised by those amounts (each well under `justify_over`).

## statement arena first chunk (baseline at b58ac93)

`bolt_workload` (callgrind, release + debuginfo; dhat). Every
`Connection::prepare` builds a new statement `Arena`. Its first
`alloc_copy_handle` (the statement text) allocates the arena's
first chunk, 4096 B, through `vec![0u8; 4096]`: a `calloc` that
glibc must `memset`, because the block is a recycled one. It also
allocates the arena's three bookkeeping lists (`chunks`, `owned`,
`offs`). The `Statement` frees all of it when it drops, and the
next `prepare` allocates it again. In this workload almost every
statement fits in that one chunk: 4,816 zeroed chunk allocations
for 4,810 prepares at n=2000.

| n    | total Ir    | `prepare` inclusive  | `alloc_copy_handle` from `prepare` | dhat blocks | dhat bytes  | t-gmax      |
|------|-------------|----------------------|------------------------------------|-------------|-------------|-------------|
| 500  | 169,843,764 | 39,768,113 (23.41%)  | 6,602,261 (3.89%), 1,210 calls     | 140,544     | 43,393,950  | 483,209 B   |
| 1000 | 384,541,425 | 79,490,294 (20.67%)  | 12,885,725 (3.35%), 2,410 calls    | 306,207     | 100,138,649 | 854,108 B   |
| 2000 | 893,809,665 | 158,066,910 (17.68%) | 26,186,058 (2.93%), 4,810 calls    | 715,350     | 242,771,890 | 1,623,412 B |

n=2000, by self cost: memset is 6.05% of all Ir. Of that, 4.19% is
called from `calloc` (9,086 calls). `__rust_alloc_zeroed` callers:
`Arena::alloc_pos` 23,765,355 Ir (2.66%, 4,816 calls), then
`build_leaf_image_inserted` 2.00%. The statement chunks are
4,810 × 4,096 B = 19.7 MB of the 242.8 MB that dhat counts (8.1%):
11.4% at n=500 and 9.9% at n=1000.

Reproduce: `CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_workload`;
`cp target/release/examples/bolt_workload bw`;
`valgrind --tool=callgrind --callgrind-out-file=cg.out ./bw 2000`;
`callgrind_annotate --inclusive=yes cg.out | grep -E 'Connection<.*>>::prepare::|alloc_copy_handle'`;
`valgrind --tool=dhat ./bw 2000`

### After: a dropped statement's arena waits for the next prepare

The `Connection` holds an `ArenaSlot` (`Rc<Cell<Option<Arena>>>`). A
`Statement`'s arena is a `HomedArena`: it derefs to the `Arena`, and
when it drops it parks the arena in the slot if the arena kept to its
first chunk. An arena that grew is freed as before. `prepare` takes
the parked arena when it has exactly the chunk that a fresh arena's
first allocation (the statement text) would add (`Arena::renew`,
through the `next_cap` growth rule that `alloc_pos` now shares).
Allocations, growth, `ArenaExhausted` and the high-water stat are
therefore those of a fresh arena; only the chunk's stale bytes
differ, and every arena allocation writes its slice before reading
it.

The drop logic sits on the lifetime-free field, not on `Statement`.
A `Drop` impl on `Statement` would keep its `&mut Connection` borrow
live to the end of scope. That fails to compile existing callers
(E0499 in `tests/dialect.rs` and others), so it would be an API
break. No new `unsafe`: `reusable` and `renew` reach the arena's
state through `UnsafeCell::get_mut`.

Workload checksums are identical (176089 / 657610 / 4083309).

| n    | total before | total after | Δ total | `prepare` before | `prepare` after | Δ prepare   |
|------|--------------|-------------|---------|------------------|-----------------|-------------|
| 500  | 169,843,764  | 162,959,071 | -4.05%  | 39,768,113       | 33,560,466      | **-15.61%** |
| 1000 | 384,541,425  | 370,415,783 | -3.67%  | 79,490,294       | 66,833,272      | **-15.92%** |
| 2000 | 893,809,665  | 867,463,500 | -2.95%  | 158,066,910      | 134,114,303     | **-15.15%** |

dhat:

| n    | bytes before | bytes after | Δ bytes     | blocks before | blocks after | Δ blocks |
|------|--------------|-------------|-------------|---------------|--------------|----------|
| 500  | 43,393,950   | 38,248,574  | **-11.86%** | 140,544       | 135,709      | -3.44%   |
| 1000 | 100,138,649  | 89,886,073  | **-10.24%** | 306,207       | 296,572      | -3.15%   |
| 2000 | 242,771,890  | 222,304,914 | -8.43%      | 715,350       | 696,115      | -2.69%   |

That is 4 blocks fewer per prepare: the chunk and the arena's three
bookkeeping lists. t-gmax is +128 B (483,337 / 854,236 / 1,623,540 B):
the slot's `Rc` and the parked chunk while it waits. memset falls
from 6.05% to 3.95% of all Ir at n=2000 (54.0 M -> 34.3 M).

Size gates: tiny +556 B, full +744 B, max +296 B, xl +376 B. Ratchets
are raised by those amounts, each well under `justify_over`.

## read-path row copies (baseline at 0f7551a)

`bolt_workload` (callgrind, release + debuginfo; dhat). Every row a
query reads is built in three or four heap lists, each copied from the
last. `decode_record_into` borrows the fields into a `Value` list,
then `decode_index_entry` (index entries) or `decode_rec` (table rows)
copies them into an `OwnedValue` list. Then `eval_row` clones that list
into a third one, with a one-entry `rowids` list. The two read-path
callers (`source_row`, and the covering-index rows of `access_rows`)
keep only `vals`, so the source list and `rowids` are freed straight
away.

| n    | total Ir    | dhat blocks | dhat bytes  | t-gmax      |
|------|-------------|-------------|-------------|-------------|
| 500  | 162,960,856 | 135,709     | 38,248,574  | 483,337 B   |
| 1000 | 370,414,066 | 296,572     | 89,886,073  | 854,236 B   |
| 2000 | 867,461,587 | 696,115     | 222,304,914 | 1,623,540 B |

n=2000 dhat blocks by first hipp frame: `decode_record_into`'s
`Value` list 45,089 (6.48%; 25,528 of them under
`decode_index_entry`), `decode_index_entry`'s `OwnedValue` list
25,528 (3.67%), `eval_row`'s `vals` 20,400 (2.93%) and `rowids`
20,400 (2.93%), `decode_rec`'s list 4,440 (0.64%). Inclusive Ir:
`decode_index_entry` 23,893,531 (2.75%), `eval_row` 12,817,068
(1.48%), `decode_rec` from `source_row` 5,953,924 (0.69%).

Reproduce: `CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_workload`;
`cp target/release/examples/bolt_workload bw`;
`valgrind --tool=callgrind --callgrind-out-file=cg.out ./bw 2000`;
`callgrind_annotate --inclusive=yes cg.out | grep -E 'decode_index_entry|rules::eval_row|decode_rec'`;
`valgrind --tool=dhat ./bw 2000`

### After: decode into the owned list, force the values in place

`record::decode_record_each` runs `decode_record_into`'s decode and
checks but hands each field to a callback instead of collecting a
borrowed list. `decode_index_entry`, `decode_rec` and
`session::decode_source_row` (the join's scan rows) push the owned
values straight from it. The callback is a `&mut dyn FnMut`, so those
three share one copy of the decoder; `decode_record_into` (every table
scan) keeps its own inlined copy and is unchanged. `rules::eval_vals`
is `eval_row` on an owned record: it sets the rowid alias and forces
REAL in place, so it makes no second list, no `rowids` list and no
copy of a text value. `source_row` and the covering-index rows of
`access_rows` use it. The other `eval_row` callers, which need the
`RowData`, are unchanged.

Workload checksums are identical (176089 / 657610 / 4083309). A script
that exercises VIRTUAL and STORED generated columns, ALTER TABLE ADD
COLUMN defaults, the rowid alias, REAL forcing, covering and DESC
indexes, a WITHOUT ROWID table with a secondary index, inner and LEFT
joins, and UPDATE gives byte-identical output and `.db` files from
`hipp` before and after, at UTF-8, UTF-16le and UTF-16be. Its output
also matches Python's sqlite3 (3.45, not the pin).

| n    | blocks before | blocks after | Δ blocks    | total Ir before | total Ir after | Δ Ir   |
|------|---------------|--------------|-------------|-----------------|----------------|--------|
| 500  | 135,709       | 125,071      | -7.84%      | 162,960,856     | 160,264,343    | -1.65% |
| 1000 | 296,572       | 269,206      | -9.23%      | 370,414,066     | 363,344,545    | -1.91% |
| 2000 | 696,115       | 616,947      | **-11.37%** | 867,461,587     | 846,879,088    | -2.37% |

dhat bytes -2.42% / -2.71% / -3.25% (37,324,364 / 87,452,773 /
215,090,022). t-gmax is +108 / +115 / +7,115 B (483,445 / 854,351 /
1,630,655 B). The allocation floor (10%) is cleared at n=2000 only.
The share grows with n because the covering-index `COUNT(*)` scans and
the join probes grow faster than the per-statement work.

n=2000 inclusive Ir: `decode_index_entry` 23,893,531 -> 17,466,041
(-26.9%); `eval_row` 12,817,068 -> `eval_vals` 1,713,600 (-86.6%);
`source_row` 10,804,464 -> 6,353,957 (-41.2%); `access_rows`
114,085,533 -> 95,390,083 (-16.4%).

A first version made `decode_record_each` generic over the callback.
That inlined three more copies of the decoder: full +1,656 B, max
+1,664 B, xl +1,520 B. The shared `dyn` copy costs +0.13% Ir at n=2000
against it (846,879,088 vs 845,797,900) and saves about 1 KB of code.

Size gates: tiny unchanged; full +680 B, max +696 B, xl +584 B. Ratchets
are raised by those amounts, each well under `justify_over`.

## index leaf insert rewrites every cell (baseline at fd2714f)

`bolt_workload` (callgrind, release + debuginfo). An index insert
whose cell fits its leaf rebuilds the leaf image
(`write_index_leaf_inserted`): it zeroes the 4 KiB frame, then copies
each old cell with its own `copy_from_slice` and writes each pointer
through an out-of-line `put_be_u16`. The leaves of the workload's two
`CREATE INDEX` builds hold up to ~400 cells, so the 4,000 inserts copy
1,290,788 cells one at a time. The cells of a leaf this function wrote
already sit back to back in key order, so most of those copies are
adjacent.

| n    | total Ir    |
|------|-------------|
| 500  | 160,264,293 |
| 1000 | 363,344,467 |
| 2000 | 846,879,010 |

n=2000: `index_insert_core` 323,354,222 inclusive (38.18%). The leaf
rewrite is at least 82.4 M Ir (9.7%): its own lines and calls in
`btree.rs` 47,773,110 (`put_be_u16` 10,326,304 over 1,290,788 calls,
`padded_cell_len` 5,147,384), `memcpy` from `index_insert_core`
18,396,680 over 1,290,788 calls, and the frame `memset` 16,213,446
over 3,942 calls. The `index_search_raw` validation scan that
measures the cells is a separate 122,035,949 (14.41%).

Reproduce: `CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_workload`;
`cp target/release/examples/bolt_workload bw`;
`valgrind --tool=callgrind --callgrind-out-file=cg.out ./bw 2000`;
`callgrind_annotate --inclusive=yes cg.out | grep -E 'index_insert_core|memcpy|memset'`;
`callgrind_annotate --auto=yes cg.out src/btree.rs` (the
`write_index_leaf_inserted` lines)

### After: copy runs of adjacent cells, zero only the gap

`write_index_leaf_inserted` still walks the cells in key order and
places them back to back from the page end. An old cell that sits
directly below the previous one in `old` extends the pending run, and
each run is copied once (`flush_run`). Only the gap between the pointer
array and the cells is zeroed, since the header, pointers and cells
cover the rest. A cell's padding is still read from `old`, zero past
the page end. Pointers are written as two bytes in place.

Workload checksums are identical (176089 / 657610 / 4083309). A
script with rowid and WITHOUT ROWID tables, DESC, NOCASE, multi-column
and BLOB-key indexes (some spilling to overflow pages), interleaved
DELETE / UPDATE, and `CREATE INDEX` on a populated table gives
byte-identical output and `.db` files from `hipp` before and after, at
UTF-8, UTF-16le and UTF-16be. So do 3,000 inserts into two indexes of a
database Python's sqlite3 (3.45) wrote with every third row deleted,
whose leaves are not back to back. `PRAGMA integrity_check` is `ok`
in both.

| n    | total Ir before | total Ir after | Δ Ir       |
|------|-----------------|----------------|------------|
| 500  | 160,264,293     | 150,566,893    | -6.05%     |
| 1000 | 363,344,467     | 339,261,753    | -6.63%     |
| 2000 | 846,879,010     | 792,261,441    | **-6.45%** |

n=2000: `index_insert_core` 323,354,222 -> 268,736,757 inclusive
(-16.9%). `memcpy` 61,772,133 -> 44,531,298 (the 1,290,788 per-cell
calls from `index_insert_core` are gone); `memset` 34,289,394 ->
19,838,941 (`index_insert_core`'s share 16,213,446 -> 1,762,993);
`put_be_u16` 10,420,912 -> 94,608. The per-cell loop is still O(cells)
(the run check, `padded_cell_len` and the two pointer bytes), and the
`index_search_raw` scan that validates every cell is unchanged.

Size gates: tiny unchanged; full +280 B, max +224 B, xl +224 B.
Ratchets are raised by those amounts, each well under `justify_over`.

## Rowid equality probes seek twice (baseline at 09e2342)

A new workload, `examples/bolt_lookup.rs`, covers primary-key reads:
`n` rows into two tables through prepared, bound INSERTs, `4n`
executions of one prepared `SELECT ... WHERE id = ?1` (one key in 8
misses), and two joins that probe `t`'s rowid B-tree once per `u` row
(`ON t.id = u.t_id`, and `WHERE t.id = u.id`). Reproduce as above with
`--example bolt_lookup`.

In the default (xl) build, a join's inner rowid probe goes through
`Statement::access_rows`. That calls `access_walk`, which runs
`btree::seek_rowid` for each probe value to check that the row exists
and keeps only the rowid. `access_rows` then runs `seek_rowid` again
for the same rowid to read the payload. Every probed row is found by
two root-to-leaf descents and its payload assembled twice.

| n    | bolt_lookup Ir | bolt_workload Ir |
|------|----------------|------------------|
| 500  | 111,111,914    | 150,567,164      |
| 1000 | 226,677,446    | 339,262,020      |
| 2000 | 457,235,038    | 792,261,712      |

n=2000, callgrind inclusive:

| workload      | `join_next` (join probes) | `seek_rowid` from `access_walk` (the first seek) |
|---------------|---------------------------|--------------------------------------------------|
| bolt_lookup   | 66,552,538 (14.56%)       | 13,648,038 (2.98%; 4,000 calls; 20.5% of `join_next`) |
| bolt_workload | 140,959,377 (17.79%)      | 10,683,560 (1.35%; 2,400 calls)                  |

dhat, n=2000: bolt_lookup 474,219 blocks / 114,058,802 B; bolt_workload
616,947 blocks / 215,090,023 B.

For context, the same bolt_lookup in the `full` build (no `planner`)
runs 857,614,344 / 2,950,798,552 / 10,764,388,197 Ir at n=500 / 1000 /
2000. Joins run in FROM order there, so each join reads `t` in full
once per `u` row (`cond_body` 48.4% inclusive). This is the documented
behaviour of full and max, and this change does not touch it.

### After: keep each probe's payload from the seek that found it

`access_walk` gains an optional payload sink. On the rowid-equality path
it keeps the payload of each row its existence seek finds, and
`access_rows` decodes those rows instead of seeking each rowid again. The
bounds and probe lists are evaluated exactly as before, by the same code.
Every other caller passes `None`.

An earlier version duplicated `access_walk`'s bound and probe-list
evaluation in `access_rows`. It ran 0.5 points fewer instructions
(bolt_lookup -3.37% at n=2000) but cost +1,032 B on max and +1,200 B on
xl, so the sink version was kept.

Workload checksums are identical before and after (bolt_lookup 632644 /
2513377 / 10066877, bolt_workload 176089 / 657610 / 4083309).

| workload      | n    | Ir before   | Ir after    | Δ Ir   |
|---------------|------|-------------|-------------|--------|
| bolt_lookup   | 500  | 111,111,914 | 108,039,018 | -2.77% |
| bolt_lookup   | 1000 | 226,677,446 | 220,041,752 | -2.93% |
| bolt_lookup   | 2000 | 457,235,038 | 444,065,425 | -2.88% |
| bolt_workload | 500  | 150,567,164 | 148,793,223 | -1.18% |
| bolt_workload | 1000 | 339,262,020 | 335,326,161 | -1.16% |
| bolt_workload | 2000 | 792,261,712 | 782,265,226 | -1.26% |

The join statements themselves, measured as `join_next` inclusive at n=2000:

| workload      | before      | after       | Δ          |
|---------------|-------------|-------------|------------|
| bolt_lookup   | 66,552,538  | 53,378,508  | **-19.8%** |
| bolt_workload | 140,959,377 | 130,913,325 | -7.1%      |

`seek_rowid` inclusive (every caller) at n=2000 drops from 52,474,168 to
38,899,493 on bolt_lookup and from 30,190,113 to 19,954,135 on
bolt_workload, which is one descent per probe. dhat blocks: bolt_lookup
474,219 -> 462,219 (-2.5%), bolt_workload 616,947 -> 609,747 (-1.2%).
Bytes are flat (+0.10% / +0.07%).

Size gates: tiny and full unchanged (no `access_rows` there), max +224 B,
xl +256 B.

## Every execution re-expands a statement with nothing to expand (baseline at 006ea57)

A prepared statement with parameters is planned again on every
execution (`Statement::replan`: `bind_ast` substitutes the values,
then `Connection::plan`). `plan_inner` first calls `expand_ast`, which
clones the bound tree and walks it twice (expand, then fix) even when
the statement names no view or CTE and holds no subquery, so the walk
changes nothing. bolt_lookup prepares each statement once and runs it
12,000 times at n=2000, so this is paid 12,000 times.

Workload: `examples/bolt_lookup.rs` (unchanged), `MemStorage`, release
with debuginfo:

```
CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_lookup --example bolt_workload
valgrind --tool=callgrind --callgrind-out-file=cg.out target/release/examples/bolt_lookup 2000
callgrind_annotate --inclusive=yes cg.out | grep -E 'expand_ast|::plan |plan_inner|Expander'
```

| workload      | n    | Ir          |
|---------------|------|-------------|
| bolt_lookup   | 500  | 108,043,810 |
| bolt_lookup   | 1000 | 220,048,558 |
| bolt_lookup   | 2000 | 444,070,231 |
| bolt_workload | 500  | 148,795,737 |
| bolt_workload | 1000 | 335,326,709 |
| bolt_workload | 2000 | 782,267,712 |

bolt_lookup at n=2000, callgrind inclusive:

| function                                   | Ir          | %      | calls  |
|--------------------------------------------|-------------|--------|--------|
| `Connection::plan` (from `step` / replan)  | 118,997,540 | 26.80% | 12,009 |
| ↳ `expand_ast`                             | 54,579,291  | 12.29% | 12,009 |
| ↳↳ `Expander::ast` (two walks)             | 40,267,668  | 9.07%  | 24,010 |
| ↳↳ `Ast::clone`                            | 11,633,936  | 2.62%  | 12,005 |
| ↳ `plan_select`                            | 21,178,811  | 4.77%  | 8,003  |
| `bind_ast`                                 | 18,600,338  | 4.19%  | 12,000 |

Within the walk, `outer_of` (16,006 calls, 11.4M), `sources` (13.6M)
and `share_views` (4.5M) compute shapes that only matter for FROM
subqueries, views and CTEs. None of the 12,000 statements has any.

dhat, bolt_lookup n=2000: 462,219 blocks / 114,172,335 B.
Workload checksums: bolt_lookup 632644 / 2513377 / 10066877,
bolt_workload 176089 / 657610 / 4083309.

bolt_workload prepares every statement from text once and has no
parameters, so it plans each statement once. It is measured to show
that the change does not cost it anything.

### After: return early when there is nothing to expand

`expand_ast` first asks `nothing_to_expand`, which checks for a SELECT
or INSERT ... VALUES with no WITH, compound, VALUES core, WINDOW
clause, subquery or function clause (FILTER / ORDER BY / OVER), and
whose FROM sources are all tables of main named without a schema. It
also requires that the statement is not being planned inside a stored
view or trigger body (`fix_main`). For such a statement the two walks
have no effect. The table lookup goes the same way as in
`att_source` and `source`, `flat` stays false on non-subquery
sources, and `omit_order`, `share_views` and the materialization ids
only touch FROM subqueries and CTE references. The only error they can
raise is `Expander::widths`, which the fast path checks too. The
statement then plans as written, with no clone.

Workload checksums are identical before and after.

| workload      | n    | Ir before   | Ir after    | Δ Ir        |
|---------------|------|-------------|-------------|-------------|
| bolt_lookup   | 500  | 108,043,810 | 94,434,806  | **-12.60%** |
| bolt_lookup   | 1000 | 220,048,558 | 193,210,329 | **-12.20%** |
| bolt_lookup   | 2000 | 444,070,231 | 389,763,157 | **-12.23%** |
| bolt_workload | 500  | 148,795,737 | 146,780,214 | -1.35%      |
| bolt_workload | 1000 | 335,326,709 | 329,131,565 | -1.85%      |
| bolt_workload | 2000 | 782,267,712 | 770,924,743 | -1.45%      |

`expand_ast` inclusive at n=2000 on bolt_lookup goes from 54,579,291
to 7,236,004 (-86.7%), and the check itself costs 702,261 Ir.

dhat, bolt_lookup n=2000: 462,219 → 390,184 blocks (**-15.58%**),
114,172,335 → 109,114,072 B (-4.43%), peak unchanged (361,490 B).

Equivalence check: the full `cargo test --workspace --no-fail-fast`
was run before and after the change, both times with `HIPP_ORACLE`
pointing at the `hipp` CLI built from the baseline commit. That made
the differential tests compare the changed library with the unchanged
one. The pin was not reachable from the build machine. Both runs gave
1,136 passed and 213 failed (the failures are tests where hipp's own
shell differs from the pin). Apart from test order and timings, the
two outputs are identical.

Size gates: tiny unchanged (no `sql`), full +808 B, max +816 B,
xl +832 B.

## Index leaf inserts walk and rewrite every cell (baseline at 2ce282d)

`bolt_workload` (callgrind, release + debuginfo). Issue #9's last
open item. An index insert whose cell fits its leaf first ran
`index_search_raw`, which validated every cell on every page of the
descent and summed their sizes, and then `write_index_leaf_inserted`,
which rewrote the whole leaf in key order. Both are O(cells on the
page); the binary search itself visits only ~log2(n) cells. SQLite's
`insertCell` does neither: it takes the cell's space from a freeblock
or the top of the gap and shifts the pointer array.

| n    | total Ir    |
|------|-------------|
| 500  | 165,858,470 |
| 1000 | 368,194,741 |
| 2000 | 845,952,735 |

n=2000: `index_insert_core` 268,172,710 inclusive (31.69%), of which
`index_search_raw` 122,124,813 (14.43%) and
`ins_balance_index_leaf_window` 49,925,207 (5.90%).

Reproduce: `CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_workload`;
`valgrind --tool=callgrind --callgrind-out-file=cg.out target/release/examples/bolt_workload 2000`;
`callgrind_annotate --inclusive=yes cg.out | grep -E 'index_insert_core|index_search_raw|ins_balance_index'`

### After: the pin's insertCell

`index_search_raw` is a plain binary search (each visited cell is
still laid out and checked before it is compared). The leaf's free
space comes from `index_leaf_free`, the pin's `btreeComputeFreeSpace`
(gap + fragments + freeblocks, O(freeblocks)). A cell that fits goes
in through `index_leaf_insert_in_place`: `allocate_space`,
`page_find_slot` and `defragment_page` port `allocateSpace`,
`pageFindSlot` and `defragmentPage` from the 3.54.1 `btree.c`. A cell
that does not fit takes the balance path as before.

Workload checksums are identical (176089 / 657610 / 4083309).

| n    | total Ir before | total Ir after | Δ Ir        |
|------|-----------------|----------------|-------------|
| 500  | 165,858,470     | 136,208,742    | -17.88%     |
| 1000 | 368,194,741     | 296,199,741    | -19.55%     |
| 2000 | 845,952,735     | 681,355,314    | **-19.46%** |

n=2000: `index_insert_core` 268,172,710 -> 103,377,216 inclusive
(-61.5%); `index_search_raw` 122,124,813 -> 24,460,126. dhat at
n=2000: 596,134 -> 589,033 blocks, 221,055,427 -> 215,756,808 bytes
(-2.4%). The balance (`ins_balance_index_leaf_window`, #49) is now the
largest part of the index build.

The page bytes change, toward the pin's: `tests/index_insert_inplace_v17.rs`
builds each file with the oracle, runs the same INSERTs through hipp
on a copy, and requires byte-identical pages after every statement
(random-order keys in two indexes; freeblock reuse whole, with
fragments, and from a block's tail; both defragment paths). All three
tests fail on 2ce282d and pass after.

Size gates: tiny unchanged; full +672 B, max +592 B, xl +720 B.

## Table interior pages allocate one vector per divider (baseline at ea54467)

Workload: `examples/bolt_overflow.rs` (new). It inserts n rows through a
bound, prepared INSERT in one transaction. Each row has a ~6 KiB TEXT
body that spills to overflow pages, so a table leaf holds only a few
cells and splits every few rows. The harness then reads every third body
by rowid, sums `length(body)` and runs a `substr` filter over all rows.
`MemStorage`, release with debuginfo:

```
CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_overflow
valgrind --tool=callgrind --callgrind-out-file=cg.out target/release/examples/bolt_overflow 1000
valgrind --tool=dhat --dhat-out-file=dh.json target/release/examples/bolt_overflow 1000
callgrind_annotate --inclusive=yes cg.out | grep -E 'write_interior_page|interior_need|build_interior_image'
```

Each leaf split rewrites the parent interior page from its parsed
`(child, key)` pairs. `interior_need` (which measures the page) and
`build_interior_image` (which writes it) both encode every divider's
varint into a fresh heap `AVec`, once per pair, on every split. The
parent holds hundreds of pairs, so this cost grows with the table.

| n    | total Ir      | `write_interior_page` incl. | `interior_need` incl. | together |
|------|---------------|-----------------------------|-----------------------|----------|
| 500  | 529,483,059   | 25,957,680 (4.90%)          | 18,301,180 (3.46%)    | 8.36%    |
| 1000 | 1,163,810,955 | 89,822,602 (7.72%)          | 67,408,072 (5.79%)    | 13.51%   |
| 2000 | 2,478,591,171 | 230,260,588 (9.29%)         | 171,667,055 (6.93%)   | 16.22%   |

dhat, n=1000: 787,934 blocks / 287,568,027 B, peak 9,155,842 B.
466,126 of those blocks (59.2%) are allocated under `interior_need` or
`build_interior_image`. Checksums: 4077654 / 8168304 / 16330451.

### After: measure divider varints without allocating, encode them into one scratch vector

`interior_need` (and `varint_len`, which the delete balance uses) now
compute a varint's length arithmetically with `record::varint_size`.
`build_interior_image` writes each cell's child pointer straight into the
page image and encodes the key varint into a single scratch vector that
it reuses across the page. The bytes written and their order are
unchanged, and so are the workload checksums.

| n    | Ir before     | Ir after      | Δ Ir        |
|------|---------------|---------------|-------------|
| 500  | 529,483,059   | 495,575,270   | **-6.40%**  |
| 1000 | 1,163,810,955 | 1,049,249,332 | **-9.84%**  |
| 2000 | 2,478,591,171 | 2,160,527,451 | **-12.83%** |

`write_interior_page` inclusive at n=1000 falls from 89,822,602 to
36,006,055 Ir (-59.9%). `interior_need` is now small enough to be inlined
and no longer appears in the profile; before, it cost 67,408,072 Ir.

dhat, n=1000: 787,934 → 323,079 blocks (**-59.0%**), 287,568,027 →
283,113,364 B (-1.55%), peak 9,155,842 → 9,155,350 B.

Equivalence check: `cargo test --workspace --no-fail-fast`, run with
`HIPP_ORACLE` set to the `hipp` CLI built from the baseline commit
(the pinned SQLite could not be downloaded in this environment). 1,449
tests pass. The same 38 tests fail before and after the change, and all
of them need a real SQLite oracle (pin version, parser-stack messages,
documented differences, the pin's freeblock layout).

Size gates: tiny -160 B, full -208 B, max +16 B (a codegen shift), xl -24 B.

## Per-row futures copied into fresh Boxes (baseline at 513037d)

Workload: `examples/bolt_window.rs` (new). It fills a 5-column sales
table through a bound INSERT, then builds two indexes over the populated
table, runs five window-function queries (running sums, ranks, a moving
average, `LAG`) and two recursive CTEs (a 20n-row counter, and an n-row
counter joined to the table by rowid). The second argument runs one
phase alone (`index`, `window`, `cte`, `none`). `MemStorage`, release
with debuginfo:

```
CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_window
valgrind --tool=callgrind --callgrind-out-file=cg.out target/release/examples/bolt_window 2000
valgrind --tool=dhat --dhat-out-file=dh.json target/release/examples/bolt_window 2000
```

The profile's top self cost is `memcpy` (14.5% of the `cte` phase), and
most of it is `Box::pin` moving a large future into a new heap block:
once per joined row per level in `join_step` (recursive, so boxed),
and once per returned row where `step_query` boxed `stream_step`. A
`-Zprint-type-sizes` build gives the sizes: the `join_step` future was
6,624 B and the `stream_step` future 6,520 B. Both are that large because
of rarely taken awaits, chiefly `access_rows` (6,216 B: the coroutine
layout leaves most of it padding), which a non-lateral level never runs.

| n=2000 (all phases) | Ir          | `memcpy` into Boxes          | dhat bytes    | dhat blocks |
|---------------------|-------------|------------------------------|---------------|-------------|
| baseline            | 998,981,912 | 87,017,872 (8.71%)\*        | 1,164,857,730 | 1,275,326   |

\* From the profile recorded in the harness commit (999,441,989 Ir in
that build; the rebuilt baseline differs by 0.05%).

### After: box the rare awaits in `join_step`; await `stream_step` in place

`join_step` boxes its `lateral_rows`, `auto_lookup` and `access_rows`
awaits, so its own future drops to 576 B. In optimized builds,
`step_query` awaits `stream_step` in place: its future shares space with
`run_query`'s, so `step_query` stays at 6,936 B and `step` at 7,664 B,
the same as before, and a row no longer allocates. Unoptimized builds
still box it, because their frames do not overlap (the reason
`cold_step!` exists). Rows, order and errors are unchanged.

Variants measured and rejected: boxing `level_open` (or `access_rows`
inside it) shrinks `stream_step` to 2,088 / 3,272 B, but it allocates
once per inner-loop open, so `bolt_lookup` ran 1.4% more instructions.

| workload, n=2000     | Ir before   | Ir after    | Δ Ir        | bytes before  | bytes after | Δ bytes     |
|----------------------|-------------|-------------|-------------|---------------|-------------|-------------|
| bolt_window (all)    | 998,981,912 | 861,427,152 | **-13.77%** | 1,164,857,730 | 335,490,370 | **-71.20%** |
| bolt_window `cte`    | 668,029,610 | 546,419,701 | **-18.20%** |               |             |             |
| bolt_window `window` | 290,003,484 | 279,550,647 | -3.60%      |               |             |             |
| bolt_lookup          | 392,059,116 | 390,365,609 | -0.43%      | 112,090,706   | 105,055,642 | -6.28%      |
| bolt_workload        | 683,190,323 | 679,657,996 | -0.52%      | 215,755,014   | 199,735,390 | -7.42%      |

dhat blocks, bolt_window: 1,275,326 → 1,235,324 (-3.1%). Peak heap
5,837,745 → 5,831,225 B. Checksums are unchanged (bolt_window 808102000).

Measured on top of open PR #102 (which inlines `join_step`'s leaf level,
and so removes part of the same per-row boxing), this change still takes
bolt_window from 928,503,907 to 842,202,133 Ir (-9.30%; `cte` phase
619,357,902 → 531,080,700, -14.25%) and from 820,745,862 to 305,874,486
bytes allocated (-62.73%).
