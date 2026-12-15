//! A size-changing UPDATE that keeps its rowid puts the new cell in
//! place of the old one in one descent (`btree_replace`) when the leaf
//! needs no balance either way. Its file must be byte-identical to
//! the delete-then-insert path it short-cuts: each UPDATE here is
//! mirrored on a twin database by a DELETE and an INSERT of the same
//! row, and the two files are compared after every step. The steps
//! cover the fast path and each of its fallbacks (a split, an
//! underfull leaf, overflow cells on either side, a root leaf).

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

async fn exec(db: &mut Connection<MemStorage>, sql: &str) {
    let mut st = db.prepare(sql).await.expect("prepare");
    while st.step().await.expect("step") == Step::Row {}
}

struct Twin {
    upd: Connection<MemStorage>,
    upd_mem: MemStorage,
    del: Connection<MemStorage>,
    del_mem: MemStorage,
    g: Vec<i64>,
}

impl Twin {
    async fn new(rows: i64, name: impl Fn(i64) -> String) -> Self {
        let upd_mem = MemStorage::new();
        let del_mem = MemStorage::new();
        let mut upd = Connection::open(upd_mem.clone(), Config::default())
            .await
            .expect("open");
        let mut del = Connection::open(del_mem.clone(), Config::default())
            .await
            .expect("open");
        let mut g = vec![0];
        for db in [&mut upd, &mut del] {
            exec(
                db,
                "CREATE TABLE t (id INTEGER PRIMARY KEY, g INTEGER, name TEXT)",
            )
            .await;
            exec(db, "BEGIN").await;
            for i in 1..=rows {
                exec(
                    db,
                    &format!("INSERT INTO t VALUES ({i}, {}, '{}')", i % 7, name(i)),
                )
                .await;
            }
            exec(db, "COMMIT").await;
        }
        for i in 1..=rows {
            g.push(i % 7);
        }
        let t = Twin {
            upd,
            upd_mem,
            del,
            del_mem,
            g,
        };
        t.check("load");
        t
    }

    /// Set row `id`'s name to `name` on both databases, in one
    /// transaction each.
    async fn set(&mut self, id: i64, name: &str) {
        exec(
            &mut self.upd,
            &format!("UPDATE t SET name = '{name}' WHERE id = {id}"),
        )
        .await;
        let g = self.g[id as usize];
        exec(&mut self.del, "BEGIN").await;
        exec(&mut self.del, &format!("DELETE FROM t WHERE id = {id}")).await;
        exec(
            &mut self.del,
            &format!("INSERT INTO t VALUES ({id}, {g}, '{name}')"),
        )
        .await;
        exec(&mut self.del, "COMMIT").await;
        self.check(&format!("id {id} -> {} bytes", name.len()));
    }

    fn check(&self, what: &str) {
        let (a, b) = (self.upd_mem.snapshot(), self.del_mem.snapshot());
        assert_eq!(a.len(), b.len(), "file length differs after {what}");
        if let Some(at) = a.iter().zip(&b).position(|(x, y)| x != y) {
            panic!(
                "files differ after {what} at byte {at} (page {})",
                at / 4096 + 1
            );
        }
    }
}

#[test]
fn size_changing_updates_match_delete_then_insert() {
    block_on(async {
        let mut t = Twin::new(400, |i| format!("name-{i}")).await;
        // The fast path: rows grow and shrink a little, all over the
        // tree.
        for i in (1..=400).step_by(3) {
            t.set(i, &format!("renamed-{i}")).await;
        }
        for i in (1..=400).step_by(7) {
            t.set(i, "x").await;
        }
        // A row that no longer fits its leaf: the insert splits.
        t.set(200, &"w".repeat(2000)).await;
        // A row that spills to overflow pages, then shrinks back: the
        // old cell owns an overflow chain.
        t.set(150, &"v".repeat(6000)).await;
        t.set(150, "short").await;
        // Shrink a run of neighbours until their leaf falls underfull:
        // the delete balances.
        for i in 300..=340 {
            t.set(i, "").await;
        }
        for i in 300..=340 {
            t.set(i, &format!("back-{i}")).await;
        }
    });
}

#[test]
fn root_leaf_updates_match_delete_then_insert() {
    block_on(async {
        // A table small enough to live in its root leaf: no underfull
        // check applies, and the last update no longer fits the root.
        let mut t = Twin::new(5, |i| format!("r{i}")).await;
        for i in 1..=5 {
            t.set(i, &format!("root-row-{i}")).await;
        }
        t.set(3, "").await;
        t.set(2, &"z".repeat(3000)).await;
        t.set(4, &"y".repeat(1500)).await;
    });
}
