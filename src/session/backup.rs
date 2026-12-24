//! Whole-database images (v0.17, #65): what SQLite's online backup API
//! does in one step. [`Connection::backup_image`] is the source side of
//! `sqlite3_backup_step(p, -1)` and [`Connection::restore_image`] its
//! destination side, so a database can be copied between connections
//! whose storages differ (a file and a `MemStorage`), as the shell's
//! `.backup` and `.restore` do.
//!
//! Generic and called by no other part of the library, so a build that
//! does not use them carries nothing for them.

use super::Connection;
use crate::arena::AVec;
use crate::error::{Error, SchemaKind};
#[cfg(feature = "locking")]
use crate::pager::share::Access;
use crate::pager::{PIN_VERSION_NUMBER, put_be_u32};
use crate::storage::Storage;

type Result<T, E> = core::result::Result<T, Error<E>>;

impl<S: Storage> Connection<S> {
    /// The bytes of the database file of `schema` (`main`, `temp` or an
    /// attached name; any case) as its last commit left it, a WAL's
    /// frames included.
    ///
    /// # Errors
    ///
    /// `Error::OperationInFlight` while a write transaction is open on
    /// it (SQLite: "database is locked"), `SchemaKind::UnknownDatabase`
    /// for a name that is no database, and what reading it raises.
    pub async fn backup_image(&mut self, schema: &[u8]) -> Result<AVec<u8>, S::Error> {
        if schema.eq_ignore_ascii_case(b"main") {
            return self.image().await;
        }
        #[cfg(feature = "attach")]
        if let Some(i) = self.att_index(schema) {
            let Some(a) = self.attached.as_mut_slice().get_mut(i) else {
                return Err(unknown());
            };
            return alloc::boxed::Box::pin(a.conn.image()).await;
        }
        if schema.eq_ignore_ascii_case(b"temp") {
            return match self.temp.as_deref_mut() {
                Some(t) => t.image().await.map_err(super::temp::mem_err),
                None => Ok(AVec::new()),
            };
        }
        Err(unknown())
    }

    /// Replace the database of `schema` (`main` or an attached name)
    /// with `image`, in one crash-safe transaction: the bytes as given
    /// but for the header's page count, change counter and schema
    /// cookie, which go on from this database's own, as SQLite's
    /// backup leaves them. An empty `image` makes an empty database.
    ///
    /// # Errors
    ///
    /// `Error::OperationInFlight` inside a transaction (SQLite:
    /// "destination database is in use"), `SchemaKind::UnknownDatabase`
    /// for a name that is no database, and what `image` raises when it
    /// is not a database.
    pub async fn restore_image(&mut self, schema: &[u8], image: &[u8]) -> Result<(), S::Error> {
        if schema.eq_ignore_ascii_case(b"main") {
            return self.set_image(image).await;
        }
        #[cfg(feature = "attach")]
        if let Some(i) = self.att_index(schema) {
            let Some(a) = self.attached.as_mut_slice().get_mut(i) else {
                return Err(unknown());
            };
            return alloc::boxed::Box::pin(a.conn.set_image(image)).await;
        }
        Err(unknown())
    }

    async fn image(&mut self) -> Result<AVec<u8>, S::Error> {
        if self.pager.in_txn() {
            return Err(Error::OperationInFlight);
        }
        // (The locks go with the guard.)
        #[cfg(feature = "locking")]
        let _held = {
            self.pager.enter(Access::Read).await?;
            self.pager.hold(false)
        };
        let mut out = AVec::new();
        for page in 1..=self.pager.page_count() {
            let idx = self.pager.load(page).await?;
            out.extend_from_slice(self.pager.frame_data(idx));
        }
        Ok(out)
    }

    async fn set_image(&mut self, image: &[u8]) -> Result<(), S::Error> {
        if self.pager.in_txn() || self.in_explicit_transaction() {
            return Err(Error::OperationInFlight);
        }
        #[cfg(feature = "locking")]
        {
            self.pager.enter(Access::Write).await?;
            let held = self.pager.hold(false);
            let r = self.write_image(image).await;
            drop(held);
            self.settle().await;
            r
        }
        #[cfg(not(feature = "locking"))]
        self.write_image(image).await
    }

    /// `set_image`, with the database's write lock held.
    async fn write_image(&mut self, image: &[u8]) -> Result<(), S::Error> {
        let mut img = AVec::new();
        if image.is_empty() {
            img.extend_from_slice(&crate::pager::initial_page1(self.pager.page_size()));
        } else {
            img.extend_from_slice(image);
        }
        // (A database nothing has been written to counts from 0.)
        let h = self.pager.header();
        let counter = h.change_counter.wrapping_add(1);
        let cookie = h.schema_cookie.wrapping_add(1);
        #[cfg(feature = "wal")]
        let wal = self.pager.wal_mode();
        let parsed = crate::pager::parse_db_header::<S::Error>(img.as_slice(), img.len() as u64)?;
        let pages = u32::try_from(img.len() / parsed.page_size.max(1) as usize)
            .map_err(|_| Error::Unsupported)?;
        let d = img.as_mut_slice();
        put_be_u32(d, 24, counter);
        put_be_u32(d, 28, pages);
        put_be_u32(d, 40, cookie);
        put_be_u32(d, 92, counter);
        put_be_u32(d, 96, PIN_VERSION_NUMBER);
        #[cfg(feature = "wal")]
        if wal && let Some(v) = d.get_mut(18..20) {
            v.copy_from_slice(&[2, 2]);
        }
        #[cfg(feature = "utf16")]
        let enc = parsed.text_enc;
        self.pager
            .replace_image(img.as_slice(), parsed.page_size)
            .await?;
        #[cfg(feature = "utf16")]
        self.set_text_enc(enc);
        self.rebuild_catalog().await
    }

    /// The deepest expression tree, parser stack and trigger nesting
    /// this connection's later statements may have
    /// (`Config::depth_limits`, `Config::max_trigger_depth`; SQLite's
    /// `sqlite3_limit`), each kept where `None`.
    pub fn set_depth_limits(
        &mut self,
        expr: Option<usize>,
        parser: Option<usize>,
        trigger: Option<usize>,
    ) {
        if let Some(n) = expr {
            self.cfg.max_expr_depth = n;
        }
        if let Some(n) = parser {
            self.cfg.max_parser_depth = n;
        }
        #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
        if let Some(n) = trigger {
            self.cfg.max_trigger_depth = n;
        }
        #[cfg(not(any(feature = "triggers", feature = "foreign_keys")))]
        let _ = trigger;
    }
}

fn unknown<E>() -> Error<E> {
    Error::Schema {
        kind: SchemaKind::UnknownDatabase,
    }
}
