//! In-place index-leaf inserts (#9), differentially vs the oracle.
//!
//! An index entry that fits its leaf goes in as the pin's
//! `insertCell` puts it: its bytes come from a freeblock
//! (`pageFindSlot`) or the top of the gap (`allocateSpace`),
//! defragmenting the page first when neither holds it, and the
//! pointer array shifts by one slot. No other cell moves, so the
//! leaf's bytes are the pin's own.
//!
//! Each test builds one file with the oracle, copies it, and then
//! runs the same statements on both copies: every INSERT on the
//! twin through hipp, every DELETE (the pin's freeblocks are the
//! point) through the oracle on both. After each step every page
//! but page 1 (whose header names the writing library's version)
//! must be byte-identical. The workloads stay inside one leaf per
//! index, so no balance is involved.

mod common;

use std::path::{Path, PathBuf};

use hipp::storage::block_on;
use hipp::{Config, Connection, FileStorage, Step};

/// One step of a twin script.
enum Op {
    /// Run through hipp on the twin and the oracle on the reference.
    Insert(String),
    /// Run through the oracle on both files.
    Delete(String),
}

fn hipp_exec(path: &Path, sql: &str) {
    let fs = FileStorage::open(path).expect("open file");
    block_on(async {
        let mut db = Connection::open(fs, Config::default())
            .await
            .expect("open db");
        let mut st = db.prepare(sql).await.expect("prepare");
        assert_eq!(st.step().await.expect("step"), Step::Done, "{sql}");
    });
}

/// Pages 2.. of the two files (only `only`, when given), compared
/// page by page.
fn assert_same_pages(
    tag: &str,
    step: usize,
    sql: &str,
    (oracle, twin): (&Path, &Path),
    only: Option<usize>,
) {
    let a = std::fs::read(oracle).expect("read oracle file");
    let b = std::fs::read(twin).expect("read twin file");
    assert_eq!(
        a.len(),
        b.len(),
        "{tag}: file sizes differ after step {step} ({sql})"
    );
    let ps = usize::from(u16::from_be_bytes([a[16], a[17]]));
    for (i, (x, y)) in a.chunks(ps).zip(b.chunks(ps)).enumerate().skip(1) {
        if only.is_some_and(|p| p != i + 1) {
            continue;
        }
        if x != y {
            let at = x.iter().zip(y).position(|(p, q)| p != q).unwrap_or(0);
            panic!(
                "{tag}: page {} differs at byte {at} after step {step} ({sql})",
                i + 1
            );
        }
    }
}

/// Freeblocks and fragmented bytes of index leaf `page` in `path`.
fn leaf_free_shape(path: &Path, page: usize) -> (usize, u8) {
    let a = std::fs::read(path).expect("read file");
    let ps = usize::from(u16::from_be_bytes([a[16], a[17]]));
    let p = &a[(page - 1) * ps..page * ps];
    assert_eq!(p[0], 0x0A, "page {page} is an index leaf");
    let mut blocks = 0;
    let mut pc = usize::from(u16::from_be_bytes([p[1], p[2]]));
    while pc != 0 {
        blocks += 1;
        pc = usize::from(u16::from_be_bytes([p[pc], p[pc + 1]]));
    }
    (blocks, p[7])
}

fn twins(tag: &str, setup: &str) -> (PathBuf, PathBuf) {
    let oracle = common::temp_db(&format!("inplace-{tag}-oracle"));
    common::cli(&oracle, setup);
    let twin = common::temp_db(&format!("inplace-{tag}-hipp"));
    std::fs::copy(&oracle, &twin).expect("copy");
    (oracle, twin)
}

/// Run `ops` on both files, comparing pages after each (`only`: one
/// page, for the leaf tests, whose table leaf takes its rows back
/// after DELETEs through hipp's repacking table insert).
fn run(tag: &str, oracle: &Path, twin: &Path, ops: &[Op], only: Option<usize>) {
    for (i, op) in ops.iter().enumerate() {
        let sql = match op {
            Op::Insert(sql) => {
                common::cli(oracle, sql);
                hipp_exec(twin, sql);
                sql
            }
            Op::Delete(sql) => {
                common::cli(oracle, sql);
                common::cli(twin, sql);
                sql
            }
        };
        assert_same_pages(tag, i, sql, (oracle, twin), only);
    }
    assert_eq!(common::cli(twin, "PRAGMA integrity_check;").trim(), "ok");
}

fn ins(sql: impl Into<String>) -> Op {
    Op::Insert(sql.into())
}

fn del(sql: impl Into<String>) -> Op {
    Op::Delete(sql.into())
}

/// Rows in key order unlike rowid order land in the gap from the
/// top down, one after another, while the pointer array stays sorted:
/// the leaf's content order is insertion order, as the pin's.
#[test]
fn random_order_inserts_match_the_pin() {
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, g INT, name TEXT);
                 CREATE INDEX t_name ON t(name);
                 CREATE INDEX t_g ON t(g DESC);";
    let (oracle, twin) = twins("random", setup);
    // A fixed LCG, so the workload is the same on every run.
    let mut seed = 0x2545_f491_u32;
    let mut next = |m: u32| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (seed >> 8) % m
    };
    let mut ops = Vec::new();
    for id in 1..=60 {
        let len = 1 + next(30) as usize;
        let name: String = (0..len)
            .map(|_| char::from(b'a' + u8::try_from(next(10)).unwrap()))
            .collect();
        ops.push(ins(format!(
            "INSERT INTO t VALUES({id}, {}, '{name}');",
            next(41)
        )));
    }
    run("random", &oracle, &twin, &ops, None);
}

const LEAF_SETUP: &str = "PRAGMA page_size=512;
    CREATE TABLE t(id INTEGER PRIMARY KEY, x TEXT);
    CREATE INDEX t_x ON t(x);";

/// The index leaf of `LEAF_SETUP` (page 1 schema, 2 table, 3 index).
const LEAF: usize = 3;

fn row(id: u32, len: usize) -> Op {
    // The key sorts by id, whatever its length.
    ins(format!(
        "INSERT INTO t VALUES({id}, printf('%03d', {id}) || '{}');",
        "z".repeat(len)
    ))
}

/// A cell of a freeblock's exact size (or up to 3 bytes smaller)
/// takes the whole block, the spare bytes becoming fragments; a
/// smaller one takes the block's tail and leaves its front on the
/// chain.
#[test]
fn inserts_reuse_freeblocks_like_the_pin() {
    let (oracle, twin) = twins("freeblock", LEAF_SETUP);
    let mut ops: Vec<Op> = (1..=16).map(|i| row(i * 10, 8)).collect();
    run("freeblock-fill", &oracle, &twin, &ops, Some(LEAF));
    ops = vec![
        del("DELETE FROM t WHERE id IN (30, 70, 120);"),
        // Same size as a freed cell: takes the block whole.
        row(31, 8),
        // Two bytes smaller: the block whole, two fragmented bytes.
        row(71, 6),
        // Much smaller: the tail of the remaining block.
        row(121, 1),
    ];
    run("freeblock", &oracle, &twin, &ops[..1], Some(LEAF));
    assert_eq!(leaf_free_shape(&oracle, LEAF), (3, 0), "three freeblocks");
    run("freeblock", &oracle, &twin, &ops[1..], Some(LEAF));
    assert_eq!(leaf_free_shape(&oracle, LEAF).1, 2, "two fragmented bytes");
}

/// A cell that fits the page's free space but neither the gap nor
/// any freeblock defragments the page first: with one or two
/// freeblocks and few fragments the pin slides the cells above the
/// blocks over them; with more it lays every cell out again.
#[test]
fn inserts_defragment_like_the_pin() {
    // Fill the leaf until its gap (33 bytes) is too small for a 44-byte cell.
    let (oracle, twin) = twins("defrag", LEAF_SETUP);
    let mut ops: Vec<Op> = (1..=21).map(|i| row(i * 10, 12)).collect();
    run("defrag-fill", &oracle, &twin, &ops, Some(LEAF));
    // Two freeblocks, no fragments: the fast path.
    ops = vec![del("DELETE FROM t WHERE id IN (40, 150);"), row(41, 36)];
    run("defrag-two", &oracle, &twin, &ops[..1], Some(LEAF));
    assert_eq!(leaf_free_shape(&oracle, LEAF), (2, 0), "two freeblocks");
    run("defrag-two", &oracle, &twin, &ops[1..], Some(LEAF));
    assert_eq!(leaf_free_shape(&oracle, LEAF).0, 0, "defragmented");

    // Three freeblocks: the full rebuild.
    ops = vec![del("DELETE FROM t WHERE id IN (20, 90, 180);"), row(91, 36)];
    run("defrag-three", &oracle, &twin, &ops[..1], Some(LEAF));
    assert_eq!(leaf_free_shape(&oracle, LEAF).0, 3, "three freeblocks");
    run("defrag-three", &oracle, &twin, &ops[1..], Some(LEAF));
    assert_eq!(leaf_free_shape(&oracle, LEAF).0, 0, "defragmented");
}
