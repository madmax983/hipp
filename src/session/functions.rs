//! Registering application-defined SQL functions (`functions`; the
//! registry and its traits are `crate::function`).

use super::*;
use crate::function::{Aggregate, Body, Context, FunctionError, FunctionFlags, WindowAggregate};

impl<S: Storage> Connection<S> {
    /// Define the SQL function `name` for calls with `n_args`
    /// arguments (-1: any number not defined separately), as the pin's
    /// `sqlite3_create_function_v2()` does. It replaces a function
    /// defined earlier for the same name and count, and hides a
    /// built-in one. Defining `like`, `glob`, `regexp` or `match` for
    /// two arguments defines that operator: `x LIKE y` is `like(y, x)`.
    ///
    /// The definition holds for this connection, its TEMP database and
    /// every attached one, until the connection closes. It is not
    /// stored in the file: a file whose schema calls the function (an
    /// index, a view) needs it defined again on each connection.
    ///
    /// ```
    /// # use hipp::storage::block_on;
    /// # use hipp::{Config, Connection, FunctionFlags, MemStorage, Step};
    /// # block_on(async {
    /// let mut db = Connection::open(MemStorage::new(), Config::default()).await?;
    /// db.create_scalar_function("double", 1, FunctionFlags::DETERMINISTIC, |c| Ok(c.int(0) * 2))?;
    /// let mut q = db.prepare("SELECT double(21)").await?;
    /// assert_eq!(q.step().await?, Step::Row);
    /// assert_eq!(q.column_i64(0), Some(42));
    /// # Ok::<(), hipp::Error<_>>(())
    /// # }).unwrap();
    /// ```
    ///
    /// # Errors
    /// `SchemaKind::FunctionDefinition` for a name over 255 bytes or an
    /// argument count outside -1 ..= 1000.
    pub fn create_scalar_function<T: Into<OwnedValue>>(
        &mut self,
        name: &str,
        n_args: i32,
        flags: FunctionFlags,
        f: impl Fn(&Context<'_>) -> core::result::Result<T, FunctionError> + 'static,
    ) -> Result<(), S::Error> {
        self.define(name, n_args, flags, Body::scalar(f))
    }

    /// Define the SQL aggregate function `name`, whose running state
    /// `init` makes for each group. The rest is as for
    /// [`create_scalar_function`](Self::create_scalar_function).
    ///
    /// # Errors
    /// As `create_scalar_function`.
    pub fn create_aggregate_function<A: Aggregate + 'static>(
        &mut self,
        name: &str,
        n_args: i32,
        flags: FunctionFlags,
        init: impl Fn() -> A + 'static,
    ) -> Result<(), S::Error> {
        self.define(name, n_args, flags, Body::aggregate(init))
    }

    /// Define the SQL function `name` as an aggregate that also takes
    /// an OVER clause, as the pin's `sqlite3_create_window_function()`
    /// does. (A build without `window` has no OVER; the function is
    /// then an aggregate.)
    ///
    /// # Errors
    /// As `create_scalar_function`.
    pub fn create_window_function<A: WindowAggregate + 'static>(
        &mut self,
        name: &str,
        n_args: i32,
        flags: FunctionFlags,
        init: impl Fn() -> A + 'static,
    ) -> Result<(), S::Error> {
        self.define(name, n_args, flags, Body::window(init))
    }

    /// Remove the function defined for this name and `n_args`; nothing
    /// happens when there is none. As on the pin, a built-in function
    /// it had replaced does not come back.
    ///
    /// # Errors
    /// As `create_scalar_function`.
    pub fn remove_function(&mut self, name: &str, n_args: i32) -> Result<(), S::Error> {
        self.define(name, n_args, FunctionFlags::NONE, Body::Removed)
    }

    fn define(
        &mut self,
        name: &str,
        n_args: i32,
        flags: FunctionFlags,
        body: Body,
    ) -> Result<(), S::Error> {
        self.env
            .notes
            .functions
            .set(name, n_args, flags, body)
            .map_err(|kind| Error::Schema { kind })
    }

    /// Define the collating sequence `name` as `compare`, which orders
    /// two strings given in UTF-8, as the pin's
    /// `sqlite3_create_collation_v2()` does. It replaces one defined
    /// earlier under that name, and NOCASE or RTRIM if named so.
    ///
    /// `compare` must be a total order that never changes: an index
    /// keeps its rows in that order in the file. A collation belongs to
    /// the connection (its TEMP and attached databases included), so a
    /// file whose tables name one needs it defined again each time it is
    /// opened. `REINDEX name` rebuilds the indexes after a change.
    ///
    /// ```
    /// # use hipp::storage::block_on;
    /// # use hipp::{Config, Connection, MemStorage, Step};
    /// # block_on(async {
    /// let mut db = Connection::open(MemStorage::new(), Config::default()).await?;
    /// db.create_collation("backwards", |a, b| b.cmp(a))?;
    /// let mut q = db.prepare("SELECT 'a' > 'b' COLLATE backwards").await?;
    /// assert_eq!(q.step().await?, Step::Row);
    /// assert_eq!(q.column_i64(0), Some(1));
    /// # Ok::<(), hipp::Error<_>>(())
    /// # }).unwrap();
    /// ```
    ///
    /// # Errors
    /// `SchemaKind::FunctionDefinition` for the name BINARY, which
    /// hipp does not let an application replace.
    pub fn create_collation(
        &mut self,
        name: &str,
        compare: impl Fn(&[u8], &[u8]) -> core::cmp::Ordering + 'static,
    ) -> Result<(), S::Error> {
        self.env
            .notes
            .collations
            .set(name, Some(alloc::rc::Rc::new(compare)))
            .map_err(|kind| Error::Schema { kind })
    }

    /// Remove the collation the application defined as `name`; nothing
    /// happens when there is none. A built-in one it had replaced comes
    /// back.
    ///
    /// # Errors
    /// As `create_collation`.
    pub fn remove_collation(&mut self, name: &str) -> Result<(), S::Error> {
        self.env
            .notes
            .collations
            .set(name, None)
            .map_err(|kind| Error::Schema { kind })
    }

    /// Read again the schema of each database of the connection that was
    /// read before the application's collations last changed.
    pub(super) async fn refresh_collations(&mut self) -> Result<(), S::Error> {
        let now = self.env.notes.collations.changes();
        if self.colls_seen != now {
            self.rebuild_catalog().await?;
        }
        if let Some(t) = self.temp.as_mut()
            && t.colls_seen != now
        {
            t.rebuild_catalog().await.map_err(temp::mem_err)?;
        }
        #[cfg(feature = "attach")]
        for a in self.attached.as_mut_slice() {
            if a.conn.colls_seen != now {
                a.conn.rebuild_catalog().await?;
            }
        }
        Ok(())
    }
}
