//! Profiling workload (valgrind --tool=callgrind / dhat target): a
//! full-text index of notes. n notes of 20 to 80 words, from a skewed
//! 5,000-word vocabulary, are loaded through one bound INSERT in one
//! transaction; then 20 ranked searches, and a transaction that edits
//! and deletes some notes, on in-memory storage.
//!
//! The number of searches is fixed, so the load dominates as n grows.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_search
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_search 1000
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

fn n() -> i64 {
    std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1_000)
}

/// A fixed-seed generator, so every run indexes the same text.
struct Rng(u64);

impl Rng {
    fn below(&mut self, m: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % m
    }

    /// A word whose rank is skewed to the common ones, as in prose.
    fn word(&mut self) -> String {
        const SYLLABLES: [&str; 18] = [
            "ta", "re", "mi", "son", "lu", "ker", "da", "vo", "ni", "pel", "qua", "sti", "gor",
            "be", "ham", "fi", "zu", "ox",
        ];
        let u = self.below(5_000);
        let mut rank = (u * u / 5_000 * self.below(5_000) / 5_000) as usize;
        let mut w = String::new();
        for _ in 0..3 {
            w.push_str(SYLLABLES[rank % 18]);
            rank /= 18;
        }
        w
    }

    fn text(&mut self, words: u64) -> String {
        (0..words)
            .map(|_| self.word())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn main() {
    let n = n();
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut rng = Rng(12_345);
        let mut total = 0i64;
        macro_rules! run {
            ($sql:expr) => {{
                let mut st = db.prepare(&$sql[..]).await.expect("prepare");
                while st.step().await.expect("step") == Step::Row {
                    total += st.column_i64(0).unwrap_or(0);
                }
            }};
        }
        run!("CREATE VIRTUAL TABLE notes USING fts5(title, body)");
        run!("BEGIN");
        {
            let mut ins = db
                .prepare("INSERT INTO notes(rowid, title, body) VALUES (?1, ?2, ?3)")
                .await
                .expect("prepare");
            for i in 1..=n {
                let words = 20 + rng.below(61);
                ins.bind_i64(1, i).expect("bind");
                ins.bind_text(2, &rng.text(4)).expect("bind");
                ins.bind_text(3, &rng.text(words)).expect("bind");
                assert_eq!(ins.step().await.expect("step"), Step::Done);
                ins.reset();
            }
        }
        run!("COMMIT");
        for _ in 0..20 {
            let q = format!("{} OR {}", rng.word(), rng.word());
            run!(format!(
                "SELECT rowid FROM notes WHERE notes MATCH '{q}' ORDER BY rank LIMIT 10"
            ));
        }
        run!("BEGIN");
        for i in (1..=n).step_by(50) {
            let body = rng.text(40);
            run!(format!(
                "UPDATE notes SET body = '{body}' WHERE rowid = {i}"
            ));
            run!(format!("DELETE FROM notes WHERE rowid = {}", i + 7));
        }
        run!("COMMIT");
        run!("SELECT count(*) FROM notes");
        run!("INSERT INTO notes(notes) VALUES ('integrity-check')");
        println!("{total}");
    });
}
