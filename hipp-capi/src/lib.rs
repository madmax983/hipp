//! SQLite's C interface (`sqlite3_open()`, `sqlite3_prepare_v2()`, ...)
//! over hipp, so that programs written against `libsqlite3` run on it
//! unchanged (ADR 0013). Build and install it with `cargo xtask capi`.
//!
//! Each function behaves as SQLite 3.54.1's documentation says it does;
//! C programs run against both in CI. What the engine cannot do returns
//! an error (`unsupported`), and a function with no way to report one is
//! left out, so a program that needs it fails to link rather than
//! misbehaves: `sqlite3_commit_hook()`, `sqlite3_rollback_hook()`,
//! `sqlite3_update_hook()` and `sqlite3_wal_hook()`.
//!
//! The `unsafe` here is the C boundary's own: pointers from the caller,
//! under the promises `sqlite3.h` asks callers to keep.

#![deny(unsafe_op_in_unsafe_fn)]
// The C interface converts between C's integer widths as SQLite does,
// and its constants keep their C names.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]

pub mod abi;
pub mod collation;
pub mod config;
pub mod db;
pub mod exec;
pub mod function;
pub mod mem;
pub mod meta;
pub mod mutex;
pub mod printf;
pub mod stmt;
mod storage;
pub mod text;
pub mod unsupported;
pub mod uri;
pub mod value;
pub mod variadic;

/// Runs `f`, turning a panic into `bad`: one may not cross into C.
fn guard<T>(bad: T, f: impl FnOnce() -> T) -> T {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(bad)
}
