//! Index and rowid access into another database's tables from a
//! statement that runs on an attached or the TEMP database (v0.17,
//! `attach_index`; issue #99).
//!
//! Such a statement (`UPDATE aux.t SET y = (SELECT a FROM m WHERE
//! m.id = t.x)`) runs on the connection of the database it writes
//! (`session::attach`), which cannot reach the others: they belong to
//! the main connection, and a TEMP database's storage is of another
//! type than theirs. So each database it reads is *lent* to it: a
//! read-only `Connection` (`Far`) holding a copy of the catalog
//! entries and statistics of the tables read, over a pager whose
//! storage (`MemStorage::far`) asks for pages instead of holding them.
//! The planner sees that connection as it sees the TEMP database from
//! main (`xindex::Own`, `Pg`), so every access path works there.
//!
//! A page is asked for through a `FarLink`: the running statement's
//! future suspends, `Host::serve`, which polls it, reads the page
//! through its database's own pager (so an open transaction's changes
//! are seen), hands it over and polls on. Nothing the statement does
//! can change a lent database, so pages and catalog copies stay
//! current until it ends. Dropping the future part-way leaves nothing
//! to undo in the lending databases.
//!
//! A statement whose triggers write other databases (`temp_triggers`,
//! `trigger::xdb`) can reach main. One of an attached database, which
//! has main's place meanwhile, is lent only the tables' names
//! (`lend_names`) and reads the databases themselves (`reach`). One of
//! the TEMP database is lent them as above, but afresh after each
//! statement of a trigger's program (`lend_again`), which may have
//! changed them; `trigger::xdb::on_temp` answers its page requests
//! (`Link`).
//!
//! Without the leaf the tables' rows are read whole before the
//! statement runs and handed over (`ExtTab::rows`).

#[cfg(feature = "attach_index")]
use super::attach::Attached;
use super::attach::{ExtReq, ExtTab, TEMP_DB};
#[cfg(feature = "attach_index")]
use super::temp::mem_err;
#[cfg(feature = "attach_index")]
use super::xindex::{Own, Pg};
use super::*;
#[cfg(feature = "attach_index")]
use crate::storage::FarLink;
#[cfg(any(feature = "attach_index", feature = "temp_triggers"))]
use crate::storage::MemError;
use crate::storage::MemStorage;
#[cfg(feature = "attach_index")]
use alloc::rc::Rc;
#[cfg(feature = "attach_index")]
use alloc::vec::Vec;
use core::future::Future;
#[cfg(feature = "attach_index")]
use core::task::Poll;

#[cfg(feature = "attach_index")]
/// `Connection::src_db` of a lent database `d` (main's numbering) is
/// `FAR | d` on the connection it is lent to, whose own is 0.
pub(super) const FAR: u8 = 0x80;

#[cfg(feature = "attach_index")]
/// The pages of a lent database kept by its borrower; the lender's
/// cache holds the rest.
const FAR_PAGES: usize = 16;

#[cfg(feature = "attach_index")]
/// A database lent to the statement of another.
pub(super) struct Far {
    /// Its number on the main connection (`ExtTab::db`).
    db: u8,
    conn: Box<Connection<MemStorage>>,
}

/// A lent table: its FROM name (schema, name) and columns.
#[cfg(all(feature = "attach_index", feature = "planner"))]
pub(super) type LentTable<'c> = (Option<AVec<u8>>, AVec<u8>, &'c crate::schema::TableDef);

/// What a routed statement gets from the other databases.
pub(super) struct Lent {
    tabs: AVec<ExtTab>,
    #[cfg(feature = "attach_index")]
    far: AVec<Far>,
    #[cfg(feature = "attach_index")]
    link: Rc<FarLink>,
}

impl Lent {
    /// Install on `c`, for the statement about to be prepared there.
    pub(super) fn install<T: Storage>(&mut self, c: &mut Connection<T>) {
        *c.ext.borrow_mut() = core::mem::take(&mut self.tabs);
        #[cfg(feature = "attach_index")]
        {
            c.far = core::mem::take(&mut self.far);
        }
    }
}

/// End `Lent::install` (a statement dropped part-way leaves it to the
/// next one's `install`).
pub(super) fn give_back<T: Storage>(c: &mut Connection<T>) {
    c.ext.borrow_mut().clear();
    #[cfg(feature = "attach_index")]
    c.far.clear();
}

#[cfg(feature = "attach_index")]
/// Lend `c`, database `db`: the tables named by `reqs`, their indexes
/// and statistics, and its pages through `link`.
async fn lend<T: Storage>(
    c: &Connection<T>,
    db: u8,
    reqs: &[ExtReq],
    link: &Rc<FarLink>,
) -> Result<Far, MemError> {
    let h = c.pager.header();
    let mut head = crate::pager::initial_page1(h.page_size);
    if let Some(b) = head.get_mut(20) {
        *b = u8::try_from(h.page_size.saturating_sub(c.pager.usable())).unwrap_or(0);
    }
    crate::pager::put_be_u32(&mut head, 28, h.page_count);
    #[cfg(feature = "utf16")]
    crate::pager::put_be_u32(&mut head, 56, crate::pager::enc_code(c.pager.text_enc()));
    let len = u64::from(h.page_count).saturating_mul(u64::from(h.page_size));
    let mut cfg = c.cfg.clone();
    cfg.vacuum_into = None;
    cfg.cache_pages = cfg.cache_pages.min(FAR_PAGES);
    let (pager, _) = Pager::open(
        MemStorage::far(Rc::clone(link), db, len, head),
        cfg.cache_pages,
        h.page_size,
        cfg.nonce_seed,
        Arena::new(Scope::Transaction, cfg.txn_init, cfg.txn_max),
    )
    .await?;
    let mut f = Connection::open(MemStorage::new(), cfg).await?;
    f.pager = pager;
    // Its errors are the statement's, and it knows the application's
    // functions (an expression index may call one).
    f.env.notes = c.env.notes.clone();
    #[cfg(feature = "utf16")]
    f.set_text_enc(c.pager.text_enc());
    f.catalog_arena = c.catalog_arena.duplicate()?;
    let ca = &c.catalog_arena;
    let named = |n: crate::arena::ABytes| {
        reqs.iter()
            .any(|r| r.db == db && eq_ci(r.name.as_slice(), handle_bytes(ca, n)))
    };
    for t in c.catalog.tables.iter().filter(|t| named(t.name)) {
        f.catalog.tables.push(t.clone());
    }
    for i in c.catalog.indexes.iter().filter(|i| named(i.table)) {
        f.catalog.indexes.push(i.clone());
    }
    f.catalog.schema_table = c.catalog.schema_table.clone();
    #[cfg(feature = "planner")]
    {
        f.stat = c.stat.clone();
    }
    #[cfg(feature = "without_rowid")]
    {
        let (t, i) = crate::wr::layouts(&f.catalog, &f.catalog_arena);
        f.pager.wr.set_layout(t, i);
    }
    Ok(Far {
        db,
        conn: Box::new(f),
    })
}

/// The databases a routed statement does not run on, answering its
/// page requests.
#[cfg(feature = "attach_index")]
pub(super) struct Host<'a, S: Storage> {
    main: &'a mut Pager<S>,
    temp: Option<&'a mut Connection<MemStorage>>,
    /// The attached databases before and after the one it runs on.
    low: &'a mut [Attached<S>],
    high: &'a mut [Attached<S>],
    link: Rc<FarLink>,
}

/// The connection a routed statement runs on.
pub(super) enum Target<'a, S: Storage> {
    Temp(&'a mut Connection<MemStorage>),
    Att(&'a mut Connection<S>),
}

#[cfg(feature = "attach_index")]
impl<S: Storage> Drop for Host<'_, S> {
    /// (A statement dropped part-way: nobody answers any more.)
    fn drop(&mut self) {
        self.link.served.set(false);
    }
}

/// (Nothing is asked for: the rows were handed over.)
#[cfg(not(feature = "attach_index"))]
pub(super) struct Host<S: Storage>(core::marker::PhantomData<S>);

#[cfg(not(feature = "attach_index"))]
impl<S: Storage> Host<S> {
    pub(super) async fn serve(
        &mut self,
        f: core::pin::Pin<Box<dyn Future<Output = ()> + '_>>,
    ) -> Result<(), S::Error> {
        f.await;
        Ok(())
    }
}

#[cfg(feature = "attach_index")]
impl<S: Storage> Host<'_, S> {
    /// Page `page` of database `db`, as its own statements see it.
    async fn page(&mut self, db: u8, page: u32) -> Result<Vec<u8>, S::Error> {
        let att = usize::from(db).wrapping_sub(2);
        let past = att.wrapping_sub(self.low.len()).wrapping_sub(1);
        let p = match db {
            0 => &mut *self.main,
            1 => {
                let Some(c) = self.temp.as_deref_mut() else {
                    return Err(Error::Unsupported);
                };
                let i = c.pager.load(page).await.map_err(mem_err)?;
                return Ok(c.pager.frame_data(i).to_vec());
            }
            _ => match self.low.get_mut(att).or(self.high.get_mut(past)) {
                Some(a) => &mut a.conn.pager,
                None => return Err(Error::Unsupported),
            },
        };
        let i = p.load(page).await?;
        Ok(p.frame_data(i).to_vec())
    }

    /// Drive `f` to its end, answering its page requests. The error
    /// that reading one met is returned: `f` itself saw only that the
    /// read failed.
    pub(super) async fn serve(
        &mut self,
        mut f: core::pin::Pin<Box<dyn Future<Output = ()> + '_>>,
    ) -> Result<(), S::Error> {
        let mut err = Ok(());
        let link = Rc::clone(&self.link);
        link.served.set(true);
        loop {
            let want = core::future::poll_fn(|cx| match f.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(None),
                Poll::Pending => match link.wanted() {
                    Some(w) => Poll::Ready(Some(w)),
                    None => Poll::Pending,
                },
            })
            .await;
            let Some((db, page)) = want else {
                break;
            };
            let got: Boxed<'_, Result<Vec<u8>, S::Error>> = Box::pin(self.page(db, page));
            link.answer(match got.await {
                Ok(p) => Some(p),
                Err(e) => {
                    err = Err(e);
                    None
                }
            });
        }
        err
    }
}

#[cfg(feature = "attach_index")]
/// A boxed future (the databases are `Connection`s too).
type Boxed<'x, T> = core::pin::Pin<Box<dyn Future<Output = T> + 'x>>;

/// Where a statement on the TEMP database run beside main
/// (`trigger::xdb::on_temp`) asks for the pages of what it was lent.
#[cfg(feature = "temp_triggers")]
#[derive(Clone, Default)]
pub(super) struct Link(#[cfg(feature = "attach_index")] Rc<FarLink>);

#[cfg(feature = "temp_triggers")]
impl Link {
    /// Someone answers from now on, or (`false`) no more.
    pub(super) fn serve(&self, on: bool) {
        #[cfg(feature = "attach_index")]
        self.0.served.set(on);
        #[cfg(not(feature = "attach_index"))]
        let _ = on;
    }

    /// The pending request: database (main's numbering) and page.
    pub(super) fn wanted(&self) -> Option<(u8, u32)> {
        #[cfg(feature = "attach_index")]
        return self.0.wanted();
        #[cfg(not(feature = "attach_index"))]
        None
    }
}

#[cfg(feature = "temp_triggers")]
impl Lent {
    pub(super) fn link(&self) -> Link {
        Link(
            #[cfg(feature = "attach_index")]
            Rc::clone(&self.link),
        )
    }
}

impl<S: Storage> Connection<S> {
    /// The tables `reqs` as sources, those main computes
    /// (`vtab_db`) with their rows when `rows`.
    #[cfg_attr(
        not(feature = "vtab_db"),
        allow(clippy::unused_async, unused_mut, unused_variables)
    )]
    async fn all_tabs(&mut self, reqs: &[ExtReq], rows: bool) -> Result<AVec<ExtTab>, S::Error> {
        let mut tabs = self.ext_tabs(reqs)?;
        #[cfg(feature = "vtab_db")]
        if reqs.iter().any(ExtReq::is_fed) {
            Box::pin(self.feed_tabs(reqs, rows, &mut tabs)).await?;
        }
        Ok(tabs)
    }
}

#[cfg(feature = "temp_triggers")]
impl<S: Storage> Connection<S> {
    /// What a statement of the TEMP database run beside main gets of
    /// the tables `reqs` (see the module docs).
    pub(super) async fn lend_beside(
        &mut self,
        reqs: &[ExtReq],
        rows: bool,
    ) -> Result<Lent, S::Error> {
        #[cfg(feature = "attach_index")]
        return self.lend_tabs(reqs, rows).await;
        #[cfg(not(feature = "attach_index"))]
        self.lend_names(reqs, rows).await
    }

    /// Answer the request `want` of `link` (on main, the TEMP
    /// database's connection being away).
    pub(super) async fn lend_page(&mut self, link: &Link, want: (u8, u32)) -> Result<(), S::Error> {
        #[cfg(feature = "attach_index")]
        {
            let page = Host {
                main: &mut self.pager,
                temp: None,
                low: self.attached.as_mut_slice(),
                high: &mut [],
                link: Rc::clone(&link.0),
            }
            .page(want.0, want.1)
            .await;
            link.serve(true);
            let (page, r) = match page {
                Ok(p) => (Some(p), Ok(())),
                Err(e) => (None, Err(e)),
            };
            link.0.answer(page);
            r
        }
        #[cfg(not(feature = "attach_index"))]
        {
            let _ = (link, want);
            Ok(())
        }
    }

    /// Lend the TEMP database's running statement what it was lent
    /// through `link` as it is now.
    pub(super) async fn lend_again(&mut self, link: &Link) -> Result<(), MemError> {
        #[cfg(not(feature = "attach_index"))]
        let _ = link;
        #[cfg(feature = "attach_index")]
        if let Some(mut t) = self.temp.take() {
            let r = self.lend_all_again(&mut t, link).await;
            self.temp = Some(t);
            return r;
        }
        Ok(())
    }

    #[cfg(feature = "attach_index")]
    async fn lend_all_again(
        &self,
        t: &mut Connection<MemStorage>,
        link: &Link,
    ) -> Result<(), MemError> {
        let mut reqs = AVec::new();
        // (What came with its rows is not read there.)
        for e in t.ext.borrow().iter().filter(|e| e.rows.is_none()) {
            reqs.push(ExtReq::of(e));
        }
        for f in t.far.as_mut_slice().iter_mut() {
            let reqs = reqs.as_slice();
            *f = match usize::from(f.db).checked_sub(2) {
                None => lend(self, f.db, reqs, &link.0).await?,
                Some(i) => match self.attached.as_slice().get(i) {
                    Some(a) => lend(&a.conn, f.db, reqs, &link.0).await?,
                    None => continue,
                },
            };
        }
        Ok(())
    }

    /// What a routed statement whose triggers reach other databases
    /// gets when it can read them itself: the names of the tables
    /// `reqs`, and a virtual table's rows (`vtab_db`) with `rows`.
    #[cfg_attr(not(feature = "vtab_db"), allow(clippy::unused_async))]
    pub(super) async fn lend_names(
        &mut self,
        reqs: &[ExtReq],
        rows: bool,
    ) -> Result<Lent, S::Error> {
        Ok(Lent {
            tabs: self.all_tabs(reqs, rows).await?,
            #[cfg(feature = "attach_index")]
            far: AVec::new(),
            #[cfg(feature = "attach_index")]
            link: Rc::default(),
        })
    }
}

#[cfg(not(feature = "attach_index"))]
impl<S: Storage> Connection<S> {
    /// Hand a routed statement the tables `reqs` of other databases,
    /// with their rows when it is about to run (`rows`).
    pub(super) async fn lend_tabs(
        &mut self,
        reqs: &[ExtReq],
        rows: bool,
    ) -> Result<Lent, S::Error> {
        let mut tabs = self.all_tabs(reqs, rows).await?;
        if rows {
            for t in tabs.as_mut_slice().iter_mut().filter(|t| t.rows.is_none()) {
                t.rows = Some(self.ext_rows(t.db, t.name.as_slice()).await?);
            }
        }
        Ok(Lent { tabs })
    }

    /// Database `db` (an attached one or `TEMP_DB`), which a statement
    /// runs on. `None` when it is gone.
    pub(super) fn apart(&mut self, db: usize, _: &Lent) -> Option<(Target<'_, S>, Host<S>)> {
        let t = if db == TEMP_DB {
            Target::Temp(self.temp.as_deref_mut()?)
        } else {
            Target::Att(&mut self.attached.as_mut_slice().get_mut(db)?.conn)
        };
        Some((t, Host(core::marker::PhantomData)))
    }
}

#[cfg(feature = "attach_index")]
impl<S: Storage> Connection<S> {
    /// Lend a routed statement the tables `reqs` of other databases.
    pub(super) async fn lend_tabs(
        &mut self,
        reqs: &[ExtReq],
        rows: bool,
    ) -> Result<Lent, S::Error> {
        let tabs = self.all_tabs(reqs, rows).await?;
        let link = Rc::new(FarLink::default());
        let mut far: AVec<Far> = AVec::new();
        for r in reqs {
            #[cfg(feature = "vtab_db")]
            if r.is_fed() {
                continue;
            }
            if far.iter().any(|f| f.db == r.db) {
                continue;
            }
            let f = match r.db {
                0 => lend(self, 0, reqs, &link).await,
                1 => match self.temp.as_deref() {
                    Some(c) => lend(c, 1, reqs, &link).await,
                    None => continue,
                },
                d => match self
                    .attached
                    .as_slice()
                    .get(usize::from(d).saturating_sub(2))
                {
                    Some(a) => lend(&a.conn, d, reqs, &link).await,
                    None => continue,
                },
            };
            far.push(f.map_err(mem_err)?);
        }
        Ok(Lent { tabs, far, link })
    }

    /// Database `db` (an attached one or `TEMP_DB`) apart from the
    /// others, which answer the page requests of a statement on it
    /// that was lent `lent`. `None` when it is gone.
    pub(super) fn apart(&mut self, db: usize, lent: &Lent) -> Option<(Target<'_, S>, Host<'_, S>)> {
        let link = Rc::clone(&lent.link);
        let main = &mut self.pager;
        let temp = self.temp.as_deref_mut();
        let all = self.attached.as_mut_slice();
        if db == TEMP_DB {
            let host = Host {
                main,
                temp: None,
                low: all,
                high: &mut [],
                link,
            };
            return Some((Target::Temp(temp?), host));
        }
        if db >= all.len() {
            return None;
        }
        let (low, rest) = all.split_at_mut(db);
        let (own, high) = rest.split_first_mut()?;
        let host = Host {
            main,
            temp,
            low,
            high,
            link,
        };
        Some((Target::Att(&mut own.conn), host))
    }

    /// The tables lent to this database, by FROM name.
    #[cfg(feature = "planner")]
    pub(super) fn lent_tables(&self) -> AVec<LentTable<'_>> {
        let mut out = AVec::new();
        for e in self.ext.borrow().iter() {
            let n = e.name.as_slice();
            let t = match self.reach(e.db) {
                Some(Own::Db(c)) => c.catalog.find(&c.catalog_arena, n),
                Some(Own::Temp(c)) => c.catalog.find(&c.catalog_arena, n),
                None => None,
            };
            if let Some(t) = t {
                out.push((e.schema.clone(), e.name.clone(), t));
            }
        }
        out
    }

    /// The database `db` (main's numbering) as this one's statement
    /// reads it: lent, or main's own while this one has main's place
    /// (`trigger::xdb`).
    pub(super) fn reach(&self, db: u8) -> Option<Own<'_, S>> {
        if let Some(c) = self.lent(db) {
            return Some(Own::Temp(c));
        }
        #[cfg(feature = "temp_triggers")]
        if let Some(r) = &self.rot {
            let main = &*r.att.as_slice().get(r.db)?.conn;
            return match usize::from(db).checked_sub(2) {
                Some(i) => r.att.as_slice().get(i).map(|a| Own::Db(&*a.conn)),
                None if db == 1 => main.temp.as_deref().map(Own::Temp),
                None => Some(Own::Db(main)),
            };
        }
        None
    }

    /// The pager of `reach`.
    pub(super) fn reach_pager(&mut self, db: u8) -> Option<Pg<'_, S>> {
        if self.lent(db).is_some() {
            return self.lent_mut(db).map(|c| Pg::Temp(&mut c.pager));
        }
        #[cfg(feature = "temp_triggers")]
        if let Some(r) = &mut self.rot {
            let at = match usize::from(db).checked_sub(2) {
                Some(i) => i,
                None => r.db,
            };
            let c = &mut *r.att.as_mut_slice().get_mut(at)?.conn;
            if db == 1 {
                return c.temp.as_deref_mut().map(|c| Pg::Temp(&mut c.pager));
            }
            return Some(Pg::Db(&mut c.pager));
        }
        None
    }

    /// The database `db` (main's numbering) lent to this one.
    pub(super) fn lent(&self, db: u8) -> Option<&Connection<MemStorage>> {
        self.far.iter().find(|f| f.db == db).map(|f| &*f.conn)
    }

    /// `lent`, to read from.
    pub(super) fn lent_mut(&mut self, db: u8) -> Option<&mut Connection<MemStorage>> {
        self.far
            .as_mut_slice()
            .iter_mut()
            .find(|f| f.db == db)
            .map(|f| &mut *f.conn)
    }
}
