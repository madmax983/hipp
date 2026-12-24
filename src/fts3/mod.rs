//! FTS3 and FTS4 (leaf `fts4`): SQLite's `fts3` extension, whose
//! tables hold a full-text index in ordinary ("shadow") tables.
//!
//! This module is the synchronous half, over bytes in memory: the
//! table options ([`config`]), tokenizers ([`tok`]), query parser
//! ([`expr`]) and evaluator ([`eval`]), doclists ([`doclist`]), the
//! auxiliary functions ([`aux`]) and the index's segments ([`seg`]).
//! `session::fts3` reads and writes the shadow tables.

pub mod aux;
pub mod config;
pub mod doclist;
pub mod eval;
pub mod expr;
pub mod seg;
pub mod tok;
