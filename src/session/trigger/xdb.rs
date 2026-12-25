//! TEMP triggers that reach across databases (v0.17, leaf feature
//! `temp_triggers`; #57, #96, #98).
//!
//! A TEMP trigger may sit on a main or an attached table or view, and
//! its program may write any database. Every other trigger stays in
//! its own database, whose connection runs its program directly
//! (`Connection::run_step`). A program that reaches across databases
//! resolves names as a statement does, so main prepares each of its
//! statements through its router (`run_foreign_step`), with `NEW.x` /
//! `OLD.x` bound in the parsed statement (`Nested`, `bind_nested`).
//!
//! The statement that fires such a trigger may itself run on the TEMP
//! or an attached database, whose connection main owns and has lent
//! to it. To run a program statement, main and that connection must
//! both be free:
//!
//! - An attached one trades places with main while its statement runs
//!   (`rotate_in`), so its executor can reach main (`Connection::rot`)
//!   and give the place back for each program statement
//!   (`rotate_out`).
//! - The TEMP one has another storage type, so it can't trade places.
//!   Its statement runs as a future that main polls (`on_temp`). To run
//!   a program statement it leaves the connection in a mailbox and
//!   waits (`host_temp`); main puts the connection back in its place,
//!   runs the statement, and returns both.
//!
//! A statement of another database that reads a table-valued function
//! which answers for the whole connection (`pragma_*`, `dbstat`:
//! `MainFn`) runs in the same two ways, and asks main for its rows
//! (`call_main`).
//!
//! All databases a top-level statement writes end together: each one
//! joins the statement's frame (`Joined`, `xdb_enter`) and is
//! released, committed or rolled back with it (`xdb_end`,
//! `Statement::cross_end`).

use super::super::far::Link;
use super::*;
use crate::storage::{MemError, MemStorage};
use core::future::poll_fn;
use core::task::Poll;

/// The TEMP database's number in `TrigState::xdb` (an attached one's
/// is its index).
pub(in crate::session) const XDB_TEMP: usize = usize::MAX;
/// Main's number in `Check::db`.
pub(super) const XDB_MAIN: usize = usize::MAX - 1;

type Boxed<'x, T> = core::pin::Pin<Box<dyn core::future::Future<Output = T> + 'x>>;

/// A database that joined the running top-level statement.
#[derive(Debug)]
pub(in crate::session) struct Joined {
    pub(in crate::session) db: usize,
    /// The statement savepoint opened there inside a transaction
    /// (`None`: in autocommit, the transaction begun there).
    level: Option<usize>,
    /// Its foreign-key counters when it joined.
    #[cfg(feature = "foreign_keys")]
    fk: (i64, i64),
}

/// The TEMP database's trigger names in the pin's schema hash, whose
/// walk decides the firing order (`foreign_trigs`). It is kept, not
/// built when needed, because the hash's buckets outlive the triggers
/// that made it grow.
#[derive(Debug, Default)]
pub(in crate::session) struct Order {
    hash: super::super::pragma::PinHash,
    /// By the hash's key (`None`: a free one).
    names: AVec<Option<AVec<u8>>>,
}

impl Order {
    fn names(&self) -> impl DoubleEndedIterator<Item = &[u8]> {
        self.hash
            .walk()
            .iter()
            .filter_map(|k| self.names.as_slice().get(*k)?.as_ref())
            .map(|n| n.as_slice())
    }

    fn insert(&mut self, name: &[u8]) -> usize {
        let key = self
            .names
            .iter()
            .position(|n| n.is_none())
            .unwrap_or(self.names.len());
        let name = copy_vec(name);
        self.hash.insert(key, name.as_slice());
        match self.names.as_mut_slice().get_mut(key) {
            Some(slot) => *slot = Some(name),
            None => self.names.push(Some(name)),
        }
        key
    }

    fn remove(&mut self, key: usize) {
        self.hash.remove(key);
        if let Some(slot) = self.names.as_mut_slice().get_mut(key) {
            *slot = None;
        }
        if self.hash.walk().is_empty() {
            self.names.clear();
        }
    }

    /// Follow the new catalog, whose triggers are `now` in creation
    /// order.
    fn sync<'n>(&mut self, now: impl Iterator<Item = &'n [u8]> + Clone) {
        for key in 0..self.names.len() {
            if let Some(Some(n)) = self.names.as_slice().get(key)
                && !now.clone().any(|t| eq_ci(t, n.as_slice()))
            {
                self.remove(key);
            }
        }
        for t in now {
            if !self.names().any(|n| eq_ci(n, t)) {
                self.insert(t);
            }
        }
    }

    /// A statement with a RETURNING clause is prepared: the pin keeps
    /// it as a trigger here meanwhile, which may grow the hash.
    fn returning(&mut self) {
        if self.hash.walk().len() >= 4 {
            let key = self.insert(b"sqlite_returning");
            self.remove(key);
        }
    }
}

/// The row a TEMP trigger's program runs for, kept by the connection
/// that prepares the program's statements.
#[derive(Debug)]
pub(in crate::session) struct Nested {
    tg: Rc<Target>,
    new: Option<Kept>,
    old: Option<Kept>,
}

/// `RowRef`, owned.
type Kept = (AVec<OwnedValue>, i64, crate::query::Subs);

impl Nested {
    pub(super) fn new(tg: &Rc<Target>, bind: &crate::sql::trig::Binding<'_>) -> Rc<Nested> {
        let own = |r: Option<crate::sql::trig::RowRef<'_>>| {
            r.map(|r| {
                let mut o = AVec::new();
                o.extend_from_slice(r.vals);
                (o, r.rowid, r.subs.clone())
            })
        };
        Rc::new(Nested {
            tg: Rc::clone(tg),
            new: own(bind.new),
            old: own(bind.old),
        })
    }

    fn binding(&self) -> crate::sql::trig::Binding<'_> {
        fn row(r: &Option<Kept>) -> Option<crate::sql::trig::RowRef<'_>> {
            r.as_ref().map(|(v, id, subs)| crate::sql::trig::RowRef {
                vals: v.as_slice(),
                rowid: *id,
                subs,
            })
        }
        crate::sql::trig::Binding {
            names: self.tg.names.as_slice(),
            colls: self.tg.colls.as_slice(),
            alias: self.tg.alias,
            view: self.tg.view,
            new: row(&self.new),
            old: row(&self.old),
        }
    }
}

/// What a program statement brings to the database it runs on: the
/// firing nest (it makes `in_program` true there and counts toward the
/// depth limit), and what it binds and inherits. Empty for a top-level
/// statement whose own triggers reach across databases.
#[derive(Debug, Default)]
pub(in crate::session) struct Nest {
    stack: AVec<AVec<u8>>,
    orconf: Option<ConflictAction>,
    force: Option<ConflictAction>,
    nested: Option<Rc<Nested>>,
}

/// What `xdb_enter` displaced: the database may be in the middle of
/// a statement of its own, further up the nest.
pub(in crate::session) struct Entered {
    pub(in crate::session) joined: Option<Joined>,
    nest: Nest,
    resolve: Option<Resolve>,
    ext: AVec<super::super::attach::ExtTab>,
    #[cfg(feature = "attach_index")]
    far: AVec<super::super::far::Far>,
}

/// How a statement left the database `xdb_enter` brought it to.
#[derive(Default)]
pub(in crate::session) struct Left {
    resolve: Option<Resolve>,
    raise_msg: AVec<u8>,
    /// It failed and kept its changes (OR FAIL).
    pub(in crate::session) keep: bool,
}

/// Bring `c` into a statement of main's (see the module docs).
/// `join`: its number, unless it joined already.
pub(in crate::session) fn xdb_enter<T: Storage>(
    c: &mut Connection<T>,
    n: Nest,
    join: Option<usize>,
) -> Entered {
    let nest = Nest {
        stack: core::mem::replace(&mut c.trig.stack, n.stack),
        orconf: core::mem::replace(&mut c.trig.orconf, n.orconf),
        force: core::mem::replace(&mut c.trig.force, n.force),
        nested: core::mem::replace(&mut c.trig.nested, n.nested),
    };
    c.trig.xdb_keep = false;
    let joined = join.map(|db| {
        #[cfg(feature = "foreign_keys")]
        let fk = c.fk.frame_start();
        let level = if c.explicit_txn {
            let level = c.pager.sp_depth();
            c.pager.sp_open(None, false);
            Some(level)
        } else {
            c.explicit_txn = true;
            None
        };
        Joined {
            db,
            level,
            #[cfg(feature = "foreign_keys")]
            fk,
        }
    });
    Entered {
        joined,
        nest,
        resolve: c.trig.resolve.take(),
        ext: core::mem::take(&mut *c.ext.borrow_mut()),
        #[cfg(feature = "attach_index")]
        far: core::mem::take(&mut c.far),
    }
}

/// `xdb_enter`'s end.
pub(in crate::session) fn xdb_leave<T: Storage>(c: &mut Connection<T>, e: Entered) -> Left {
    let left = Left {
        resolve: c.trig.resolve.take(),
        raise_msg: c.env.raise_msg.borrow().clone(),
        keep: core::mem::take(&mut c.trig.xdb_keep),
    };
    c.trig.stack = e.nest.stack;
    c.trig.orconf = e.nest.orconf;
    c.trig.force = e.nest.force;
    c.trig.nested = e.nest.nested;
    c.trig.resolve = e.resolve;
    *c.ext.borrow_mut() = e.ext;
    #[cfg(feature = "attach_index")]
    {
        c.far = e.far;
    }
    left
}

/// The end of the top-level statement for a database that joined it:
/// `ok` keeps the changes (released, or committed in autocommit),
/// otherwise they are rolled back.
async fn xdb_close<T: Storage>(
    c: &mut Connection<T>,
    j: &Joined,
    ok: bool,
) -> Result<(), T::Error> {
    #[cfg(feature = "foreign_keys")]
    c.fk.frame_end(j.fk, ok, j.level.is_none());
    match j.level {
        Some(l) => {
            if c.pager.sp_depth() <= l {
                return Ok(()); // the transaction ended under it
            }
            if !ok && c.pager.sp_rollback(l).await.is_err() {
                let _ = c.pager.rollback().await;
                c.explicit_txn = false;
                return Ok(());
            }
            c.pager.sp_release(l);
            Ok(())
        }
        None => {
            // (`commit_all` committed it with main's file.)
            if !c.explicit_txn {
                return Ok(());
            }
            c.explicit_txn = false;
            let r = if ok {
                auto_commit!(c)
            } else {
                c.pager.rollback().await
            };
            c.pager.sp_clear();
            if r.is_err() {
                let _ = c.pager.rollback().await;
            }
            r
        }
    }
}

/// One statement of a program, on its way to main.
struct HostStep {
    text: AVec<u8>,
    nest: Nest,
    last: i64,
    changes: i64,
    total: i64,
}

/// What a statement of the TEMP database asks of main (`on_temp`).
enum Ask {
    /// Run a program statement.
    Step(HostStep),
    /// The rows of a table of database `.0` (main's numbering).
    Read(u8, AVec<u8>),
    /// The rows of a table-valued function that reads every database.
    #[cfg(feature = "vtab")]
    Func(MainFn),
}

/// The rows of a `MainFn`, and an error met after them.
#[cfg(feature = "vtab")]
type FnRows<S> = Result<
    (
        super::super::vtab::VRows,
        Option<Error<<S as Storage>::Error>>,
    ),
    <S as Storage>::Error,
>;

/// Main's answer to it.
enum Answer<E> {
    Step(HostDone, Result<Option<OwnedValue>, E>),
    Read(Result<super::super::temp::Rows, E>),
    #[cfg(feature = "vtab")]
    Func(Result<super::super::vtab::VRows, E>, Option<Error<E>>),
}

/// A table-valued function that answers from main (`pragma_*`,
/// `dbstat`): its module's table, its filter's arguments, and how many
/// rows are read at most.
#[cfg(feature = "vtab")]
pub(in crate::session) struct MainFn {
    pub(in crate::session) vt: crate::vtab::VtSrc,
    pub(in crate::session) argv: AVec<OwnedValue>,
    pub(in crate::session) need: Option<usize>,
}

/// Whether `sql` may read a table-valued function that answers from
/// main (`MainFn`).
fn names_main_fn(sql: &[u8]) -> bool {
    cfg!(feature = "vtab")
        && (sql.windows(7).any(|w| eq_ci(w, b"pragma_"))
            || sql.windows(6).any(|w| eq_ci(w, b"dbstat")))
}

/// `names_main_fn` of a statement of `c`, or of a view or trigger
/// there, which it may read or fire.
fn reads_main_fn<T: Storage>(c: &Connection<T>, sql: &[u8]) -> bool {
    let ca = &c.catalog_arena;
    // (A dbstat table of its own reads another database's file.)
    #[cfg(feature = "vtab_db")]
    if c.catalog.vtabs.iter().any(super::super::vtab_db::is_dbstat) {
        return true;
    }
    names_main_fn(sql)
        || c.catalog
            .views
            .iter()
            .any(|v| names_main_fn(handle_bytes(ca, v.sql)))
        || c.catalog
            .triggers
            .iter()
            .any(|t| names_main_fn(handle_bytes(ca, t.sql)))
}

/// What `Connection::aside` put away.
#[cfg(feature = "vtab")]
struct Aside {
    #[cfg(feature = "without_rowid")]
    kept: (AVec<crate::wr::Handle>, AVec<usize>, usize),
    #[cfg(feature = "pragma_tables")]
    place: crate::error::Place,
    ext: AVec<super::super::attach::ExtTab>,
    /// What the other databases' running statements were lent.
    temp: Option<Loan>,
    att: AVec<Loan>,
    txn: bool,
}

/// What a database's running statement was lent (`far::Lent`).
#[cfg(feature = "vtab")]
struct Loan {
    ext: AVec<super::super::attach::ExtTab>,
    #[cfg(feature = "attach_index")]
    far: AVec<super::super::far::Far>,
}

#[cfg(feature = "vtab")]
impl Loan {
    fn take<T: Storage>(c: &mut Connection<T>) -> Self {
        Self {
            ext: core::mem::take(&mut *c.ext.borrow_mut()),
            #[cfg(feature = "attach_index")]
            far: core::mem::take(&mut c.far),
        }
    }

    fn give<T: Storage>(self, c: &mut Connection<T>) {
        *c.ext.borrow_mut() = self.ext;
        #[cfg(feature = "attach_index")]
        {
            c.far = self.far;
        }
    }
}

/// What that statement left on main.
struct HostDone {
    left: Left,
    last: i64,
    changes: i64,
    total: i64,
}

/// An attached database's connection in main's place
/// (`Connection::rotate_in`).
pub(in crate::session) struct Rot<S: Storage> {
    /// The attached databases; main's connection is in `db`'s slot.
    pub(in crate::session) att: AVec<super::super::attach::Attached<S>>,
    pub(in crate::session) db: usize,
}

/// `rotate_in` until dropped (a statement's future may be dropped
/// anywhere).
pub(in crate::session) struct RotIn<'a, S: Storage>(pub(in crate::session) &'a mut Connection<S>);

impl<'a, S: Storage> RotIn<'a, S> {
    pub(in crate::session) fn new(c: &'a mut Connection<S>, db: usize) -> Self {
        c.rotate_in(db);
        RotIn(c)
    }
}

impl<S: Storage> Drop for RotIn<'_, S> {
    fn drop(&mut self) {
        self.0.rotate_out();
    }
}

/// `rotate_out` until dropped.
struct RotOut<'a, S: Storage>(&'a mut Connection<S>, Option<usize>);

impl<S: Storage> Drop for RotOut<'_, S> {
    fn drop(&mut self) {
        if let Some(db) = self.1 {
            self.0.rotate_in(db);
        }
    }
}

/// Where the TEMP database's connection waits while main runs a
/// statement for it (`Connection::host`).
pub(in crate::session) struct Mailbox<S: Storage>(core::cell::RefCell<Mail<S>>);

struct Mail<S: Storage> {
    /// An empty connection, to stand in for the one posted.
    spare: Option<Connection<S>>,
    out: Option<(Connection<S>, Ask)>,
    back: Option<Posted<S>>,
}

type Posted<S> = (Connection<S>, Answer<<S as Storage>::Error>);

/// The TEMP database's connection while its statement runs
/// (`on_temp`), put back in main when dropped.
struct TempOut<'a, S: Storage> {
    main: &'a mut Connection<S>,
    temp: Option<Box<Connection<MemStorage>>>,
    outer: Option<Rc<Mailbox<MemStorage>>>,
    link: Link,
}

impl<S: Storage> Drop for TempOut<'_, S> {
    fn drop(&mut self) {
        self.link.serve(false);
        // (A future dropped while main ran a statement for it: the
        // connection is in its place, a spare one is here.)
        if self.main.temp.is_none() {
            self.main.temp = self.temp.take();
        }
        if let Some(t) = self.main.temp.as_deref_mut() {
            t.host = self.outer.take();
        }
    }
}

/// Run `run` on the TEMP database's connection, serving the program
/// statements it posts (see the module docs) and the pages it asks for
/// through `link`.
pub(in crate::session) async fn on_temp<S: Storage, R: 'static>(
    main: &mut Connection<S>,
    link: Link,
    run: impl for<'x> FnOnce(&'x mut Connection<MemStorage>) -> Boxed<'x, R>,
) -> Result<(R, Option<Error<S::Error>>), S::Error> {
    let out = Rc::new(core::cell::Cell::new(None));
    let to = Rc::clone(&out);
    let lost = beside(
        main,
        link,
        Box::new(move |c| {
            let f = run(c);
            Box::pin(async move { to.set(Some(f.await)) })
        }),
    )
    .await?;
    let r = out.take().ok_or(Error::Unsupported)?;
    Ok((r, lost))
}

/// What `on_temp` runs (one copy of `beside` serves every kind).
type Run<'r> = Box<dyn for<'x> FnOnce(&'x mut Connection<MemStorage>) -> Boxed<'x, ()> + 'r>;

/// How `beside` ends.
type Beside<E> = Result<Option<Error<E>>, E>;

/// `on_temp`: the storage error of main's behind the one it met.
fn beside<'r, S: Storage>(
    main: &'r mut Connection<S>,
    link: Link,
    run: Run<'r>,
) -> Boxed<'r, Beside<S::Error>> {
    Box::pin(beside_impl(main, link, run))
}

async fn beside_impl<S: Storage>(
    main: &mut Connection<S>,
    link: Link,
    run: Run<'_>,
) -> Beside<S::Error> {
    let open: Boxed<'_, Result<Connection<MemStorage>, MemError>> =
        Box::pin(Connection::open(MemStorage::new(), Config::tiny()));
    let mail = Rc::new(Mailbox(core::cell::RefCell::new(Mail {
        spare: Some(open.await.map_err(super::super::temp::mem_err)?),
        out: None,
        back: None,
    })));
    let mut temp = main.temp.take();
    let outer = temp
        .as_deref_mut()
        .and_then(|t| t.host.replace(Rc::clone(&mail)));
    link.serve(true);
    let mut g = TempOut {
        main,
        temp,
        outer,
        link,
    };
    let TempOut {
        main, temp, link, ..
    } = &mut g;
    let Some(t) = temp.as_deref_mut() else {
        return Err(Error::Unsupported);
    };
    // A storage error of main's has no form on the TEMP database:
    // it takes the place of the error it became there.
    let mut lost = None;
    let mut lost_page = None;
    let mut fut = run(t);
    loop {
        let mut want = None;
        let got = poll_fn(|cx| match fut.as_mut().poll(cx) {
            Poll::Ready(r) => Poll::Ready(Some(r)),
            Poll::Pending if mail.0.borrow().out.is_some() => Poll::Ready(None),
            Poll::Pending => match link.wanted() {
                Some(w) => {
                    want = Some(w);
                    Poll::Ready(None)
                }
                None => Poll::Pending,
            },
        })
        .await;
        if got.is_some() {
            break;
        }
        if let Some(w) = want {
            let page: Boxed<'_, _> = Box::pin(main.lend_page(link, w));
            if let Err(e) = page.await {
                // (The reader sees only that the read failed.)
                lost_page = Some(e);
            }
            continue;
        }
        let Some((c, ask)) = mail.0.borrow_mut().out.take() else {
            return Err(Error::Unsupported);
        };
        main.temp = Some(Box::new(c));
        let step = matches!(ask, Ask::Step(_));
        let host: Boxed<'_, _> = Box::pin(main.answer(ask));
        let mut answer = host.await;
        // What the statement was lent may have changed.
        if step {
            let again: Boxed<'_, Result<(), MemError>> = Box::pin(main.lend_again(link));
            if let (Err(e), Answer::Step(_, r @ Ok(_))) = (again.await, &mut answer) {
                *r = Err(super::super::temp::mem_err(e));
            }
        }
        let Some(c) = main.temp.take() else {
            return Err(Error::Unsupported);
        };
        let mut mapped = |e| match e {
            Error::Storage(e) => {
                lost = Some(Error::Storage(e));
                Error::Unsupported
            }
            e => e.map_storage(|_| Error::Unsupported),
        };
        let answer = match answer {
            Answer::Step(done, r) => Answer::Step(done, r.map_err(&mut mapped)),
            Answer::Read(r) => Answer::Read(r.map_err(&mut mapped)),
            #[cfg(feature = "vtab")]
            Answer::Func(r, e) => Answer::Func(r.map_err(&mut mapped), e.map(&mut mapped)),
        };
        mail.0.borrow_mut().back = Some((*c, answer));
    }
    drop(fut);
    drop(g);
    Ok(lost_page.or(lost))
}

/// What a routed statement left (`R`), how it ended, and, for a
/// top-level write that joined the frame, `Statement::cross_end`'s
/// `keep`.
type Routed<R, E> = ((R, Result<(), E>), Option<bool>);

/// Run a statement (`sql`) of the TEMP database by `run`, joined to
/// the running one, or to a frame of its own when its triggers reach
/// other databases. `link`: through which it reads what it was lent.
pub(in crate::session) async fn temp_run<S: Storage, R: 'static>(
    main: &mut Connection<S>,
    sql: &[u8],
    link: Link,
    run: impl for<'x> FnOnce(&'x mut Connection<MemStorage>) -> Boxed<'x, (R, Result<(), MemError>)>,
) -> Result<Routed<R, S::Error>, S::Error> {
    let cross = main.temp_crosses(sql);
    let nest = main.xdb_nest();
    let top = cross && nest.is_none();
    let join = main.xdb_join(XDB_TEMP);
    let mut e = match main.temp.as_deref_mut() {
        Some(c) if top || nest.is_some() => Some(xdb_enter(c, nest.unwrap_or_default(), join)),
        _ => None,
    };
    let out = if cross || main.temp_main_fn(sql) {
        let f: Boxed<'_, _> = Box::pin(on_temp(main, link, run));
        f.await.map(|((x, r), lost)| {
            let r = r.map_err(super::super::temp::mem_err);
            (x, r.map_err(|e| lost.unwrap_or(e)))
        })
    } else {
        match main.temp.as_deref_mut() {
            Some(c) => {
                let (x, r) = run(c).await;
                Ok((x, r.map_err(super::super::temp::mem_err)))
            }
            None => Err(Error::Unsupported),
        }
    };
    let failed = !matches!(out, Ok((_, Ok(()))));
    let entered = e.is_some();
    let joined = e.as_mut().and_then(|e| e.joined.take());
    let left = match (main.temp.as_deref_mut(), e) {
        (Some(c), Some(e)) => xdb_leave(c, e),
        _ => Left::default(),
    };
    let keep = left.keep;
    if entered {
        main.xdb_note(joined, left, failed);
    }
    Ok((out?, top.then_some(keep)))
}

/// Run a statement of database `db` (`TEMP_DB` or an attached one)
/// that may read other databases' tables (`reqs`), joined to the
/// running one, or to a frame of its own when it is a write whose
/// triggers reach other databases. One whose triggers do, or that reads
/// a table-valued function of main's (`MainFn`), runs in main's place
/// (`RotIn`), from where it reads the tables, or beside it (`on_temp`),
/// lent them; any other is lent the tables too (`session::far`).
pub(in crate::session) async fn routed<S: Storage>(
    main: &mut Connection<S>,
    db: usize,
    sql: &str,
    reqs: &[super::super::attach::ExtReq],
    binds: AVec<OwnedValue>,
    counts: (i64, i64, i64),
) -> Result<Routed<super::super::attach::Ran, S::Error>, S::Error> {
    use super::super::attach::{TEMP_DB, run_routed};
    if db == TEMP_DB && (main.temp_crosses(sql.as_bytes()) || main.temp_main_fn(sql.as_bytes())) {
        let mut lent = main.lend_beside(reqs, true).await?;
        let link = lent.link();
        let t = alloc::string::String::from(sql);
        let f: Boxed<'_, _> = Box::pin(temp_run(main, sql.as_bytes(), link, move |c| {
            Box::pin(
                async move { run_routed(c, &t, Some(&mut lent), binds.as_slice(), counts).await },
            )
        }));
        return f.await;
    }
    let (cross, write) = main.att_crosses(db, sql.as_bytes());
    let mut lent = if cross {
        main.lend_names(reqs, true).await?
    } else {
        main.lend_tabs(reqs, true).await?
    };
    let nest = main.xdb_nest();
    let top = write && nest.is_none();
    let (join, enter) = (main.xdb_join(db), top || nest.is_some());
    let nest = nest.unwrap_or_default();
    let mut e = if !enter {
        None
    } else if db == TEMP_DB {
        main.temp.as_deref_mut().map(|c| xdb_enter(c, nest, join))
    } else {
        let a = main.attached.as_mut_slice().get_mut(db);
        a.map(|a| xdb_enter(&mut a.conn, nest, join))
    };
    let out = if cross {
        let g = RotIn::new(main, db);
        let b = binds.as_slice();
        let f: Boxed<'_, _> = Box::pin(run_routed(&mut *g.0, sql, Some(&mut lent), b, counts));
        Ok(f.await)
    } else {
        main.run_lent(db, sql, &mut lent, binds.as_slice(), counts)
            .await
    };
    let failed = !matches!(out, Ok((_, Ok(()))));
    let joined = e.as_mut().and_then(|e| e.joined.take());
    if let Some(e) = e {
        let left = if db == TEMP_DB {
            main.temp.as_deref_mut().map(|c| xdb_leave(c, e))
        } else {
            let a = main.attached.as_mut_slice().get_mut(db);
            a.map(|a| xdb_leave(&mut a.conn, e))
        };
        let left = left.unwrap_or_default();
        let keep = left.keep;
        main.xdb_note(joined, left, failed);
        return Ok((out?, top.then_some(keep)));
    }
    Ok((out?, None))
}

/// The conflict action the triggers of a program statement inherit
/// (`None`: each statement of theirs keeps its own): the program's
/// (`orconf`), else what its text states (`INSERT OR x`,
/// `UPDATE OR x`, `REPLACE`). A DELETE hands none on, as on the pin.
fn inherited<E>(
    sql: &[u8],
    orconf: Option<ConflictAction>,
    arena: &Arena,
) -> Option<ConflictAction> {
    use crate::sql::lexer::Tok;
    let toks = crate::sql::lexer::lex::<E>(sql, arena).ok()?;
    let word = |i: usize| match toks.as_slice().get(i).map(|t| t.tok) {
        Some(Tok::Ident(h, _)) => handle_bytes(arena, h),
        _ => &[],
    };
    if eq_ci(word(0), b"DELETE") {
        return None;
    }
    if orconf.is_some() {
        return orconf;
    }
    if eq_ci(word(0), b"REPLACE") {
        return Some(ConflictAction::Replace);
    }
    if !eq_ci(word(1), b"OR") {
        return None;
    }
    let w = word(2);
    [
        #[cfg(feature = "write")]
        (&b"FAIL"[..], ConflictAction::Fail),
        (&b"IGNORE"[..], ConflictAction::Ignore),
        (&b"REPLACE"[..], ConflictAction::Replace),
        (&b"ROLLBACK"[..], ConflictAction::Rollback),
        (&b"ABORT"[..], ConflictAction::Abort),
    ]
    .iter()
    .find(|x| eq_ci(x.0, w))
    .map(|x| x.1)
}

/// One statement of a trigger program as text (`when`: the WHEN
/// clause, as `SELECT 1 WHERE <expr>`).
pub(in crate::session) fn step_text(sql: &[u8], when: bool, a: usize, b: usize) -> AVec<u8> {
    let mut text = AVec::new();
    if when {
        text.extend_from_slice(b"SELECT 1 WHERE ");
    }
    text.extend_from_slice(sql.get(a..b).unwrap_or(&[]));
    text
}

/// The WHEN clause and the steps of a trigger, as `step_text` spans.
pub(in crate::session) fn spans(
    when: Option<(usize, usize)>,
    steps: &[(usize, usize)],
) -> AVec<(bool, usize, usize)> {
    let mut out = AVec::new();
    if let Some((a, b)) = when {
        out.push((true, a, b));
    }
    for (a, b) in steps {
        out.push((false, *a, *b));
    }
    out
}

/// One write whose triggers `validate_nest` checks.
struct Check {
    /// `XDB_MAIN`, `XDB_TEMP` or an attached index.
    db: usize,
    table: AVec<u8>,
    event: TrigEvent,
    /// An UPDATE's assigned columns.
    assigned: Option<AVec<AVec<u8>>>,
    /// The columns an INSERT names, and those its DO UPDATE clauses
    /// that may run assign (`Connection::upsert_runs`).
    columns: Option<AVec<AVec<u8>>>,
    upsert: Option<AVec<AVec<u8>>>,
    conflict: ConflictAction,
    /// What it hands to its triggers (`inherited`).
    passes: Option<ConflictAction>,
    /// Its database's own triggers are not checked yet either.
    deep: bool,
}

impl Check {
    /// The columns this write's UPDATE assigns.
    fn sets(&self) -> Option<&AVec<AVec<u8>>> {
        self.assigned.as_ref().or(self.upsert.as_ref())
    }

    /// What a trigger for `event` inherits from this write: a REPLACE's
    /// deletions and an upsert's UPDATE run under their own action.
    fn hands(&self, event: TrigEvent) -> Option<ConflictAction> {
        match event {
            e if e == self.event => self.passes,
            TrigEvent::Delete => Some(ConflictAction::Replace),
            _ => Some(ConflictAction::Abort),
        }
    }
}

/// The write `ast` is (`None`: it is none).
fn check_of(ast: &Ast, arena: &Arena, db: usize) -> Option<Check> {
    let (table, conflict, event, _) = write_shape(ast)?;
    let body = match ast {
        Ast::With { body, .. } => body.as_ref(),
        a => a,
    };
    let mut upsert = None;
    let mut columns = None;
    if let Ast::Insert {
        upsert: Some(u),
        columns: c,
        ..
    } = body
    {
        for u in u.chain() {
            if let crate::sql::UpsertAction::Update { assignments, .. } = &u.action {
                let sets = upsert.get_or_insert_with(AVec::new);
                for (n, _) in assignments.iter() {
                    sets.push(copy_vec(handle_bytes(arena, *n)));
                }
            }
        }
        columns = super::super::copy_names(c, arena);
    }
    Some(Check {
        db,
        table: copy_vec(handle_bytes(arena, table)),
        event,
        assigned: update_names(ast, arena),
        columns,
        upsert,
        conflict,
        passes: super::handed_on(ast),
        deep: false,
    })
}

/// The triggers a write (`w`) of `c`'s table may fire, not in `seen`
/// yet: the TEMP database's (`tc`) on it and its own.
#[allow(clippy::type_complexity)]
fn check_trigs<T: Storage>(
    c: &Connection<T>,
    tc: Option<&Connection<MemStorage>>,
    w: &Check,
    seen: &mut AVec<AVec<u8>>,
    arena: &Arena,
) -> Result<Option<(Rc<Target>, AVec<Trig>)>, T::Error> {
    let table = w.table.as_slice();
    let replace = c.fires_replaced(w);
    let fires = |t: &crate::schema::TriggerDef, ca: &Arena| {
        (t.event == w.event
            || (w.upsert.is_some() && t.event == TrigEvent::Update)
            || (replace && t.event == TrigEvent::Delete))
            && match (w.sets(), t.event) {
                (Some(cols), TrigEvent::Update) if !t.of_cols.is_empty() => {
                    t.of_cols.iter().any(|o| {
                        let o = handle_bytes(ca, *o);
                        cols.iter().any(|a| eq_ci(a.as_slice(), o))
                    })
                }
                _ => true,
            }
    };
    let mut trigs = AVec::new();
    if let Some(tc) = tc {
        for t in tc.catalog.foreign_on(&tc.catalog_arena, table, c.db_id) {
            if fires(t, &tc.catalog_arena) {
                trigs.push(c.trig_copy(t, &tc.catalog_arena, arena, true));
            }
        }
    }
    for t in c.catalog.triggers_on(&c.catalog_arena, table) {
        if fires(t, &c.catalog_arena) {
            trigs.push(c.trig_copy(t, &c.catalog_arena, arena, t.cross));
        }
    }
    let mut new = AVec::new();
    for t in trigs.into_iter() {
        // (Once per conflict action it inherits.)
        let mut key = t.key.clone();
        key.push(w.hands(t.event).map_or(0, |c| c as u8 + 1));
        if !seen.iter().any(|k| k.as_slice() == key.as_slice()) {
            seen.push(key);
            new.push(t);
        }
    }
    if new.is_empty() {
        return Ok(None);
    }
    let (names, colls, alias, view) = c.trigger_columns(table, arena)?;
    let tg = Rc::new(Target {
        names,
        colls,
        alias,
        view,
        trigs: AVec::new(),
        orconf: None,
    });
    Ok(Some((tg, new)))
}

impl<S: Storage> Connection<S> {
    /// Whether this is the main database's connection (neither the
    /// TEMP one nor an attached one).
    pub(in crate::session) fn main_db(&self) -> bool {
        self.alias.is_none() && !self.is_temp
    }

    /// The name a trigger goes by in the firing nest, which may span
    /// databases: its own database's (`temp`: the TEMP one's) and its
    /// name.
    pub(super) fn trig_key(&self, temp: bool, name: &[u8]) -> AVec<u8> {
        let mut k = AVec::new();
        k.push(if temp || self.is_temp { 1 } else { 0 });
        k.extend_from_slice(&self.db_id.to_le_bytes());
        if temp {
            // (Whichever database's table it is on, by its number.)
            k.truncate(1);
            k.extend_from_slice(&[0; 4]);
        }
        k.extend_from_slice(name);
        k
    }

    /// The TEMP database, from main's connection or from an attached
    /// one that runs in main's place.
    pub(in crate::session) fn trigger_db(&self) -> Option<&Connection<MemStorage>> {
        match &self.rot {
            Some(r) => r.att.as_slice().get(r.db)?.conn.temp.as_deref(),
            None => self.temp.as_deref(),
        }
    }

    /// The TEMP database's triggers on this database's `table`, in
    /// firing order: the pin's `sqlite3TriggerList` walks the TEMP
    /// schema's trigger hash and puts each one it finds in front, all
    /// of them before the table's own.
    pub(super) fn foreign_trigs(&self, table: &[u8], arena: &Arena) -> AVec<Trig> {
        let mut out = AVec::new();
        let Some(tc) = self.trigger_db() else {
            return out;
        };
        let ca = &tc.catalog_arena;
        if tc
            .catalog
            .foreign_on(ca, table, self.db_id)
            .next()
            .is_none()
        {
            return out;
        }
        for n in tc.trig.order.names().rev() {
            if let Some(t) = tc.catalog.find_trigger(ca, n)
                && !t.opaque
                && t.foreign
                && t.on == self.db_id
                && eq_ci(handle_bytes(ca, t.table), table)
            {
                out.push(self.trig_copy(t, ca, arena, true));
            }
        }
        out
    }

    /// Tell the TEMP triggers' hash of a RETURNING clause in the
    /// statement of tokens `toks` (`Order::returning`).
    pub(in crate::session) fn note_returning(
        &mut self,
        toks: Option<&[crate::sql::lexer::Token]>,
        arena: &Arena,
    ) {
        use crate::sql::lexer::Tok;
        if let (Some(tc), Some(toks)) = (self.temp.as_deref_mut(), toks)
            && !tc.catalog.triggers.is_empty()
            && toks.iter().any(|t| {
                matches!(t.tok, Tok::Ident(h, false) if eq_ci(handle_bytes(arena, h), b"RETURNING"))
            })
        {
            tc.trig.order.returning();
        }
    }

    /// Whether some TEMP trigger on this database's `table` is one
    /// `f` accepts.
    pub(in crate::session) fn foreign_any(
        &self,
        table: &[u8],
        f: &dyn Fn(&crate::schema::TriggerDef, &Arena) -> bool,
    ) -> bool {
        self.trigger_db().is_some_and(|tc| {
            tc.catalog
                .foreign_on(&tc.catalog_arena, table, self.db_id)
                .any(|t| f(t, &tc.catalog_arena))
        })
    }

    /// Whether the TEMP database has a BEFORE / AFTER trigger on this
    /// database's `table` for `event`.
    #[cfg(feature = "expr_index")]
    pub(super) fn foreign_fires(&self, table: &[u8], event: TrigEvent) -> bool {
        self.foreign_any(table, &|t, _| {
            t.event == event && t.time != TrigTime::Instead
        })
    }

    /// Whether `name` is a TEMP trigger on another database's table
    /// (on the TEMP database's connection).
    pub(in crate::session) fn is_foreign_trigger(&self, name: &[u8]) -> bool {
        self.is_temp
            && self
                .catalog
                .find_trigger(&self.catalog_arena, name)
                .is_some_and(|t| t.foreign)
    }

    /// Record which database's table the TEMP trigger `name` is on
    /// (`None`: a TEMP one).
    pub(in crate::session) fn bind_trigger_to(&mut self, name: &[u8], on: Option<u32>) {
        let bound = &mut self.trig.bound;
        if let Some(i) = bound.iter().position(|b| eq_ci(b.0.as_slice(), name)) {
            bound.remove_at(i);
        }
        if let Some(on) = on {
            bound.push((copy_vec(name), on));
        }
    }

    /// Mark, in the TEMP database's new catalog, the triggers on other
    /// databases' tables, and those whose programs reach another
    /// database.
    pub(in crate::session) fn mark_foreign(&mut self) {
        let ca = &self.catalog_arena;
        self.trig.order.sync(
            self.catalog
                .triggers
                .iter()
                .map(|t| handle_bytes(ca, t.name)),
        );
        let mut marks: AVec<(Option<u32>, bool)> = AVec::new();
        for t in self.catalog.triggers.iter() {
            let n = handle_bytes(&self.catalog_arena, t.name);
            let on = self
                .trig
                .bound
                .iter()
                .find(|b| eq_ci(b.0.as_slice(), n))
                .map(|b| b.1);
            marks.push((on, on.is_none() && self.crosses(t)));
        }
        for (t, (on, cross)) in self
            .catalog
            .triggers
            .as_mut_slice()
            .iter_mut()
            .zip(marks.iter())
        {
            t.foreign = on.is_some();
            t.on = on.unwrap_or(0);
            t.cross = *cross;
        }
    }

    /// Whether the program of TEMP trigger `t` names anything outside
    /// the TEMP database, or a TEMP view (which may).
    fn crosses(&self, t: &crate::schema::TriggerDef) -> bool {
        use super::super::temp::{Kind, ast_names, eponymous, is_cte, qualifier, tok_index};
        let arena = Arena::new(Scope::Statement, self.cfg.stmt_init, self.cfg.stmt_max)
            .with_functions(&self.env.notes);
        let sql = handle_bytes(&self.catalog_arena, t.sql);
        for (when, a, b) in spans(t.when, t.steps.as_slice()).iter() {
            arena.reset();
            let text = step_text(sql, *when, *a, *b);
            let Ok((ast, toks)) = crate::sql::parser::parse_trigger_step_tokens::<S::Error>(
                text.as_slice(),
                &arena,
                self.lim(),
            ) else {
                continue;
            };
            let (mut names, mut ctes) = (AVec::new(), AVec::new());
            ast_names(&ast, &mut names, &mut ctes);
            for (k, (h, kind)) in names.iter().enumerate() {
                let n = handle_bytes(&arena, *h);
                let at = tok_index(toks.as_slice(), *h);
                let own = match kind {
                    Kind::Object => match at.and_then(|i| {
                        let dot = i.checked_sub(1)?;
                        matches!(
                            toks.as_slice().get(dot).map(|x| x.tok),
                            Some(crate::sql::lexer::Tok::Dot)
                        )
                        .then_some(i)
                    }) {
                        Some(i) => {
                            qualifier(toks.as_slice(), i, &arena) == Some(true)
                                && self.catalog.find_view(&self.catalog_arena, n).is_none()
                        }
                        None => {
                            self.catalog.find(&self.catalog_arena, n).is_some()
                                || is_cte(ctes.as_slice(), k, n, &arena)
                        }
                    },
                    Kind::Func => {
                        !eponymous(n) && !n.get(..7).is_some_and(|p| eq_ci(p, b"pragma_"))
                    }
                    _ => true,
                };
                if !own {
                    return true;
                }
            }
        }
        false
    }

    /// Whether a statement (`sql`) of attached database `db` may fire
    /// TEMP triggers or read a table-valued function of main's, so it
    /// runs in main's place, and whether it is a write that may fire
    /// some, which joins the frame.
    pub(in crate::session) fn att_crosses(&self, db: usize, sql: &[u8]) -> (bool, bool) {
        // (`TEMP_DB`: `temp_crosses`.)
        let Some(a) = self.attached.as_slice().get(db) else {
            return (false, false);
        };
        let on = a.conn.db_id;
        let has = self.temp.as_deref().is_some_and(|tc| {
            tc.catalog
                .triggers
                .iter()
                .any(|t| t.foreign && t.on == on && !t.opaque)
        });
        if self.is_alter(sql) {
            // (It edits the TEMP schema too, #97.)
            let texts = self
                .temp
                .as_deref()
                .is_some_and(|tc| !tc.catalog.triggers.is_empty() || !tc.catalog.views.is_empty());
            return (texts, texts);
        }
        (
            has || reads_main_fn(&a.conn, sql),
            has && self.is_write(sql),
        )
    }

    /// Whether a statement's text is an ALTER TABLE.
    pub(in crate::session) fn is_alter(&self, sql: &[u8]) -> bool {
        self.starts_with(sql, &[b"ALTER"])
    }

    /// Whether a statement's text is one that fires triggers.
    fn is_write(&self, sql: &[u8]) -> bool {
        self.starts_with(sql, &[b"INSERT", b"REPLACE", b"UPDATE", b"DELETE", b"WITH"])
    }

    /// Whether a statement's first word is one of `words`.
    fn starts_with(&self, sql: &[u8], words: &[&[u8]]) -> bool {
        use crate::sql::lexer::Tok;
        let arena = Arena::new(Scope::Statement, self.cfg.stmt_init, self.cfg.stmt_max);
        let Ok(toks) = crate::sql::lexer::lex::<S::Error>(sql, &arena) else {
            return false;
        };
        matches!(toks.as_slice().first().map(|t| t.tok), Some(Tok::Ident(h, false))
            if words.iter().any(|w| eq_ci(handle_bytes(&arena, h), w)))
    }

    /// Whether a statement (`sql`) of the TEMP database may fire a
    /// trigger whose program reaches another database.
    fn temp_crosses(&self, sql: &[u8]) -> bool {
        self.temp
            .as_deref()
            .is_some_and(|tc| tc.catalog.triggers.iter().any(|t| t.cross && !t.opaque))
            && self.is_write(sql)
    }

    /// Whether a statement (`sql`) of the TEMP database may read a
    /// table-valued function of main's, so it runs beside main.
    pub(in crate::session) fn temp_main_fn(&self, sql: &[u8]) -> bool {
        self.temp.as_deref().is_some_and(|c| reads_main_fn(c, sql))
    }

    /// Put attached database `db` in this (the main) connection's
    /// place, and main in its slot (`Connection::rot`).
    fn rotate_in(&mut self, db: usize) {
        let mut att = core::mem::take(&mut self.attached);
        if let Some(a) = att.as_mut_slice().get_mut(db) {
            core::mem::swap(self, &mut *a.conn);
            self.rot = Some(Box::new(Rot { att, db }));
        } else {
            self.attached = att;
        }
    }

    /// Undo `rotate_in`: which database had this place.
    fn rotate_out(&mut self) -> Option<usize> {
        let r = *self.rot.take()?;
        let (mut att, db) = (r.att, r.db);
        if let Some(a) = att.as_mut_slice().get_mut(db) {
            core::mem::swap(self, &mut *a.conn);
        }
        self.attached = att;
        Some(db)
    }

    /// What the program statement running here brings to another
    /// database (`None`: none is running).
    pub(in crate::session) fn xdb_nest(&self) -> Option<Nest> {
        self.in_trigger().then(|| Nest {
            stack: self.trig.stack.clone(),
            orconf: self.trig.orconf,
            force: self.trig.force,
            nested: self.trig.nested.clone(),
        })
    }

    /// `db`, unless it joined the running statement already.
    pub(in crate::session) fn xdb_join(&self, db: usize) -> Option<usize> {
        (!self.trig.xdb.iter().any(|x| x.db == db)).then_some(db)
    }

    /// A statement routed to another database ended there: a database
    /// that joined is recorded here (on main), and a failure's
    /// resolution there becomes the program's.
    pub(in crate::session) fn xdb_note(
        &mut self,
        joined: Option<Joined>,
        left: Left,
        failed: bool,
    ) {
        if let Some(j) = joined {
            self.trig.xdb.push(j);
        }
        if failed {
            self.xdb_failed(left);
        }
    }

    fn xdb_failed(&mut self, left: Left) {
        if self.trig.resolve.is_none() && self.in_trigger() {
            self.trig.resolve = left.resolve;
        }
        // A `RAISE()` there: its message is the statement's.
        *self.env.raise_msg.borrow_mut() = left.raise_msg;
    }

    /// The end of a top-level statement for the databases that joined
    /// it (`xdb_close` on each).
    #[inline(never)]
    pub(in crate::session) fn xdb_end(&mut self, ok: bool) -> Boxed<'_, Result<(), S::Error>> {
        Box::pin(async move {
            let frames = core::mem::take(&mut self.trig.xdb);
            #[cfg(feature = "vtab_db")]
            let was = self.others_total();
            let mut r = Ok(());
            for j in frames.iter() {
                let e = if j.db == XDB_TEMP {
                    match self.temp.as_deref_mut() {
                        Some(c) => {
                            let f: Boxed<'_, Result<(), MemError>> = Box::pin(xdb_close(c, j, ok));
                            f.await.map_err(super::super::temp::mem_err)
                        }
                        None => Ok(()),
                    }
                } else {
                    match self.attached.as_mut_slice().get_mut(j.db) {
                        Some(a) => {
                            let f: Boxed<'_, Result<(), S::Error>> =
                                Box::pin(xdb_close(&mut a.conn, j, ok));
                            f.await
                        }
                        None => Ok(()),
                    }
                };
                if r.is_ok() {
                    r = e;
                }
            }
            #[cfg(feature = "vtab_db")]
            self.count_others(was);
            r
        })
    }

    /// The sum of the other databases' `total_changes()`.
    #[cfg(feature = "vtab_db")]
    fn others_total(&self) -> i64 {
        let att = self.attached.iter().map(|a| &a.conn.env);
        att.chain(self.temp.as_deref().map(|t| &t.env))
            .fold(0, |n, e| n.wrapping_add(e.total_changes.get()))
    }

    /// Count what their commits wrote since `others_total` was `was`:
    /// the pending terms of full-text tables, which go into shadow
    /// tables.
    #[cfg(feature = "vtab_db")]
    fn count_others(&self, was: i64) {
        let n = &self.env.total_changes;
        n.set(
            n.get()
                .saturating_add(self.others_total().wrapping_sub(was)),
        );
    }

    /// An autocommit statement's commit when it wrote attached
    /// databases through TEMP triggers: atomic across their files, by
    /// the super-journal (`commit_all`).
    #[inline(never)]
    pub(in crate::session) fn xdb_commit(&mut self) -> Boxed<'_, Result<(), S::Error>> {
        Box::pin(self.commit_all())
    }

    /// Whether a database that joined the top-level statement holds
    /// foreign-key violations that fail it.
    #[cfg(feature = "foreign_keys")]
    pub(in crate::session) fn xdb_fk_bad(&self) -> bool {
        self.trig.xdb.iter().any(|j| {
            let auto = j.level.is_none();
            if j.db == XDB_TEMP {
                self.temp.as_deref().is_some_and(|c| c.fk.frame_bad(auto))
            } else {
                self.attached
                    .as_slice()
                    .get(j.db)
                    .is_some_and(|a| a.conn.fk.frame_bad(auto))
            }
        })
    }

    /// DROP TABLE / DROP VIEW of this database's `table`: the TEMP
    /// triggers on it are dropped too, as on the pin.
    pub(in crate::session) async fn drop_foreign(&mut self, table: &[u8]) -> Result<(), S::Error> {
        let on = self.db_id;
        let tc = self.main_mut().and_then(|m| m.temp.as_deref_mut());
        let Some(tc) = tc else {
            return Ok(());
        };
        let mut names = AVec::new();
        for t in tc.catalog.foreign_on(&tc.catalog_arena, table, on) {
            names.push(copy_vec(handle_bytes(&tc.catalog_arena, t.name)));
        }
        for n in names.iter() {
            let mut sql = copy_vec(b"DROP TRIGGER ");
            sql.extend_from_slice(super::super::alter::quoted(n.as_slice()).as_slice());
            let f: Boxed<'_, Result<(), MemError>> =
                Box::pin(super::super::temp::run_temp(tc, sql.as_slice()));
            f.await.map_err(super::super::temp::mem_err)?;
        }
        Ok(())
    }

    /// Run one statement of a program that reaches across databases
    /// to its end (see the module docs).
    pub(super) async fn run_foreign_step(
        &mut self,
        sql: &[u8],
        when: bool,
        a: usize,
        b: usize,
        orconf: Option<ConflictAction>,
    ) -> Result<Option<OwnedValue>, S::Error> {
        let text = step_text(sql, when, a, b);
        // What the statement's own triggers inherit.
        let arena = Arena::new(Scope::Statement, self.cfg.stmt_init, self.cfg.stmt_max);
        let inherit = inherited::<S::Error>(text.as_slice(), orconf, &arena);
        drop(arena);
        if self.rot.is_none() && !self.is_temp {
            self.trig.orconf = inherit;
            let force = core::mem::replace(&mut self.trig.force, orconf);
            // The other databases' tables the firing statement reads
            // stay its own (`prepare` would forget them).
            let ext = core::mem::take(&mut *self.ext.borrow_mut());
            let r = self.run_text(text.as_slice()).await;
            *self.ext.borrow_mut() = ext;
            self.ext_changed();
            self.trig.force = force;
            return r;
        }
        let env = &self.env;
        let step = HostStep {
            text,
            nest: Nest {
                stack: self.trig.stack.clone(),
                orconf: inherit,
                force: orconf,
                nested: self.trig.nested.clone(),
            },
            last: env.last_rowid.get(),
            changes: env.changes.get(),
            total: env.total_changes.get(),
        };
        let (done, r) = if self.is_temp {
            match self.host_temp(Ask::Step(step)).await? {
                Answer::Step(done, r) => (done, r),
                _ => return Err(Error::Unsupported),
            }
        } else {
            let db = self.rotate_out();
            let g = RotOut(self, db);
            let f: Boxed<'_, _> = Box::pin(g.0.run_hosted(step));
            f.await
        };
        self.ext_changed();
        self.env.last_rowid.set(done.last);
        self.env.changes.set(done.changes);
        self.env.total_changes.set(done.total);
        if r.is_err() {
            self.xdb_failed(done.left);
        }
        r
    }

    /// A program statement ran: the rows of other databases' tables
    /// that the firing statement holds may have changed, so its next
    /// read of one reads the table again (`read_ext`).
    fn ext_changed(&self) {
        for e in self.ext.borrow_mut().as_mut_slice().iter_mut() {
            e.rows = None;
        }
    }

    /// The rows of table `name` of database `db` (main's numbering),
    /// for a statement of another database whose triggers reach
    /// across databases.
    pub(in crate::session) async fn read_ext(
        &mut self,
        db: u8,
        name: AVec<u8>,
    ) -> Result<super::super::temp::Rows, S::Error> {
        if self.host.is_some() {
            return match self.host_temp(Ask::Read(db, name)).await? {
                Answer::Read(r) => r,
                _ => Err(Error::Unsupported),
            };
        }
        let at = self.rotate_out();
        let g = RotOut(self, at);
        let f: Boxed<'_, _> = Box::pin(g.0.far_rows(db, name.as_slice()));
        f.await
    }

    /// `read_ext`, on main.
    async fn far_rows(
        &mut self,
        db: u8,
        name: &[u8],
    ) -> Result<super::super::temp::Rows, S::Error> {
        #[cfg(feature = "vtab_db")]
        if self.vt_in(usize::from(db), name).0 {
            return self.vt_rows(db, name).await;
        }
        self.ext_rows(db, name).await
    }

    /// Do what a statement of the TEMP database asks of this (the
    /// main) connection.
    async fn answer(&mut self, ask: Ask) -> Answer<S::Error> {
        match ask {
            Ask::Step(step) => {
                let (done, r) = self.run_hosted(step).await;
                Answer::Step(done, r)
            }
            Ask::Read(db, name) => Answer::Read(self.far_rows(db, name.as_slice()).await),
            #[cfg(feature = "vtab")]
            Ask::Func(f) => match self.main_fn(f).await {
                Ok((rows, e)) => Answer::Func(Ok(rows), e),
                Err(e) => Answer::Func(Err(e), None),
            },
        }
    }

    /// Whether this is another database's connection whose running
    /// statement can reach main.
    #[cfg(feature = "vtab")]
    pub(in crate::session) fn reaches_main(&self) -> bool {
        self.host.is_some() || self.rot.is_some()
    }

    /// The rows of table-valued function `f`, computed on main for a
    /// statement of this database (`reaches_main`), and an error met
    /// after them.
    #[cfg(feature = "vtab")]
    pub(in crate::session) fn call_main(&mut self, f: MainFn) -> Boxed<'_, FnRows<S>> {
        Box::pin(async move {
            if self.host.is_some() {
                return match self.host_temp(Ask::Func(f)).await? {
                    Answer::Func(r, e) => Ok((r?, e)),
                    _ => Err(Error::Unsupported),
                };
            }
            let at = self.rotate_out();
            let g = RotOut(self, at);
            g.0.main_fn(f).await
        })
    }

    /// `call_main`, on main: inside a statement that reads nothing.
    #[cfg(feature = "vtab")]
    async fn main_fn(&mut self, f: MainFn) -> FnRows<S> {
        let was = self.aside();
        let r = async {
            let prep: Prep<'_, '_, S> = Box::pin(self.prepare("SELECT 1"));
            prep.await?.main_fn_rows(&f).await
        }
        .await;
        self.aside_end(was);
        r
    }

    /// The rows of virtual table `name` of database `db` (main's
    /// numbering), read on main for another database's statement while
    /// it runs (`read_ext`).
    #[cfg(feature = "vtab_db")]
    async fn vt_rows(&mut self, db: u8, name: &[u8]) -> Result<super::super::temp::Rows, S::Error> {
        let was = self.aside();
        let mut reqs = AVec::new();
        reqs.push(self.vt_req(None, name, db));
        let mut tabs = AVec::new();
        let r = self.feed_tabs(reqs.as_slice(), true, &mut tabs).await;
        self.aside_end(was);
        r?;
        let rows = tabs.into_iter().next().and_then(|t| t.rows);
        rows.ok_or(Error::Unsupported)
    }

    /// Put away what a query run on main inside another statement would
    /// disturb.
    #[cfg(feature = "vtab")]
    fn aside(&mut self) -> Aside {
        // (The query may prepare statements on those databases.)
        let mut att = AVec::new();
        for a in self.attached.as_mut_slice() {
            att.push(Loan::take(&mut a.conn));
        }
        Aside {
            temp: self.temp.as_deref_mut().map(Loan::take),
            att,
            #[cfg(feature = "without_rowid")]
            kept: self.pager.wr.take_handles(),
            #[cfg(feature = "pragma_tables")]
            place: self.env.notes.place(),
            ext: core::mem::take(&mut *self.ext.borrow_mut()),
            // (The firing statement's changes here are not to end.)
            txn: core::mem::replace(&mut self.explicit_txn, true),
        }
    }

    /// `aside`'s end.
    #[cfg(feature = "vtab")]
    fn aside_end(&mut self, was: Aside) {
        self.explicit_txn = was.txn;
        self.att_txn_ended();
        *self.ext.borrow_mut() = was.ext;
        if let (Some(c), Some(l)) = (self.temp.as_deref_mut(), was.temp) {
            l.give(c);
        }
        for (a, l) in self.attached.as_mut_slice().iter_mut().zip(was.att) {
            l.give(&mut a.conn);
        }
        #[cfg(feature = "pragma_tables")]
        self.env.notes.set_place(was.place);
        #[cfg(feature = "without_rowid")]
        self.pager.wr.put_handles(was.kept);
    }

    /// Post what a statement of the TEMP database needs to main
    /// (`on_temp`) and wait for its answer.
    async fn host_temp(&mut self, ask: Ask) -> Result<Answer<S::Error>, S::Error> {
        let Some(mail) = self.host.clone() else {
            return Err(Error::Unsupported);
        };
        {
            let mut m = mail.0.borrow_mut();
            let Some(spare) = m.spare.take() else {
                return Err(Error::Unsupported);
            };
            m.out = Some((core::mem::replace(self, spare), ask));
        }
        // (`on_temp` polls again once the answer is there.)
        let (c, answer) = poll_fn(|_| match mail.0.borrow_mut().back.take() {
            Some(b) => Poll::Ready(b),
            None => Poll::Pending,
        })
        .await;
        mail.0.borrow_mut().spare = Some(core::mem::replace(self, c));
        Ok(answer)
    }

    /// Run a program statement for another database's trigger on this
    /// (the main) connection, in the firing statement's counters.
    async fn run_hosted(
        &mut self,
        step: HostStep,
    ) -> (HostDone, Result<Option<OwnedValue>, S::Error>) {
        let e = xdb_enter(self, step.nest, None);
        let txn = core::mem::replace(&mut self.explicit_txn, true);
        let env = &self.env;
        let was = (
            env.pending.get(),
            env.last_rowid.replace(step.last),
            env.changes.replace(step.changes),
            env.total_changes.replace(step.total),
        );
        // The statement that fires this one may have opened a statement
        // journal: what full-text tables held before it is flushed now,
        // not what this statement gives them.
        #[cfg(all(feature = "vtab_db", feature = "fts5"))]
        let ready = {
            let r = self.fts_spread(None).await;
            self.env.last_rowid.set(step.last);
            self.env.changes.set(step.changes);
            r
        };
        #[cfg(not(all(feature = "vtab_db", feature = "fts5")))]
        let ready = Ok(());
        let r = match ready {
            Ok(()) => self.run_text(step.text.as_slice()).await,
            Err(e) => Err(e),
        };
        let env = &self.env;
        env.pending.set(was.0);
        let (last, changes, total) = (
            env.last_rowid.replace(was.1),
            env.changes.replace(was.2),
            env.total_changes.replace(was.3),
        );
        self.explicit_txn = txn;
        let done = HostDone {
            left: xdb_leave(self, e),
            last,
            changes,
            total,
        };
        (done, r)
    }

    /// Prepare a program statement and run it to its end; a failure
    /// noted as a program statement's. The first column of its first
    /// row (for a WHEN clause).
    async fn run_text(&mut self, text: &[u8]) -> Result<Option<OwnedValue>, S::Error> {
        let Ok(text) = core::str::from_utf8(text) else {
            return Err(Error::Unsupported);
        };
        let prep: Prep<'_, '_, S> = Box::pin(self.prepare(text));
        let mut st = match prep.await {
            Ok(st) => st,
            Err(e) => {
                self.note_failure(&e, None, false);
                return Err(e);
            }
        };
        let mut first = None;
        loop {
            let step: Boxed<'_, Result<Step, S::Error>> = Box::pin(st.step());
            match step.await {
                Ok(Step::Row) => {
                    if first.is_none() {
                        first = Some(
                            st.column_value(0)
                                .map_or(OwnedValue::Null, OwnedValue::from_value),
                        );
                    }
                }
                Ok(Step::Done) => return Ok(first),
                Err(e) => {
                    let rb = st.resolves_rollback(&e);
                    // (A routed one's failure was noted where it ran.)
                    let c = st.fail_act.get().or(ast_conflict(&st.ast));
                    st.conn.note_failure(&e, c, rb);
                    return Err(e);
                }
            }
        }
    }

    /// Bind a program statement just parsed here: its `NEW.x` /
    /// `OLD.x`, and the conflict action it inherits. Any other
    /// statement is left alone.
    #[inline(never)]
    pub(in crate::session) fn bind_nested(
        &self,
        ast: &mut Ast,
        arena: &Arena,
    ) -> Result<(), S::Error> {
        let Some(n) = self.trig.nested.as_ref().filter(|_| self.in_trigger()) else {
            return Ok(());
        };
        let bind = n.binding();
        // (The pin's message names the column.)
        for (q, c) in crate::sql::trig::trigger_refs::<S::Error>(ast, arena)?.iter() {
            let (q, c) = (handle_bytes(arena, *q), handle_bytes(arena, *c));
            if crate::sql::trig::ref_value::<S::Error>(&bind, q, c).is_err() {
                return Err(crate::error::named(
                    arena,
                    SchemaKind::UnknownColumn,
                    &[b"no such column: ", q, b".", c],
                ));
            }
        }
        crate::sql::trig::bind_trigger::<S::Error>(ast, &bind, arena)?;
        if let Some(c) = self.trig.force {
            force_conflict(ast, c);
        }
        Ok(())
    }

    /// Prepare every statement of the programs across databases that a
    /// top-level write (`ast`, or a routed `plan`) may run, however
    /// deep in the nest, over all-NULL rows: a statement whose TEMP
    /// triggers do not resolve fails when it is prepared, as on the
    /// pin. Each trigger is checked once. Errors only the values could
    /// cause are not reported. `validate_triggers` checks the
    /// triggers that stay in the write's own database.
    pub(in crate::session) async fn validate_nest(
        &mut self,
        ast: &Ast,
        plan: &Plan,
        arena: &Arena,
    ) -> Result<(), S::Error> {
        let any = self
            .temp
            .as_deref()
            .is_some_and(|tc| tc.catalog.triggers.iter().any(|t| t.foreign || t.cross));
        // (The triggers a foreign key's action fires are checked here
        // too, in every database.)
        #[cfg(feature = "foreign_keys")]
        let any = any
            || (self.prag.foreign_keys
                && (!self.catalog.triggers.is_empty()
                    || self
                        .temp
                        .as_deref()
                        .is_some_and(|c| !c.catalog.triggers.is_empty())
                    || self
                        .attached
                        .iter()
                        .any(|a| !a.conn.catalog.triggers.is_empty())));
        if !any {
            return Ok(());
        }
        let parse = |sql: &[u8], db: usize| {
            let ast = crate::sql::parser::parse_trigger_step::<S::Error>(sql, arena, self.lim());
            ast.ok().and_then(|a| check_of(&a, arena, db))
        };
        let top = match plan {
            Plan::Temp { sql, feed, .. } => parse(sql.as_slice(), XDB_TEMP)
                .filter(|_| feed.as_ref().is_none_or(|f| !f.creates())),
            Plan::Att(p) => parse(p.sql(), p.db()),
            _ => check_of(ast, arena, XDB_MAIN),
        };
        let mut work = AVec::new();
        if let Some(w) = top {
            work.push(w);
        }
        let mut seen = AVec::new();
        while let Some(w) = work.pop() {
            self.validate_one(w, &mut seen, &mut work, arena).await?;
        }
        Ok(())
    }

    /// Whether write `w`'s REPLACE deletions fire DELETE triggers.
    fn fires_replaced(&self, w: &Check) -> bool {
        let sets = w.assigned.as_ref().map(|a| a.as_slice());
        w.event != TrigEvent::Delete
            && self.prag.recursive_triggers
            && self.table_replaces(w.table.as_slice(), w.conflict, sets)
    }

    /// `validate_triggers` for each event of write `w` of this database.
    fn validate_write(&self, w: &Check, arena: &Arena) -> Result<(), S::Error> {
        for event in [TrigEvent::Insert, TrigEvent::Update, TrigEvent::Delete] {
            if event == w.event
                || (event == TrigEvent::Update && w.upsert.is_some())
                || (event == TrigEvent::Delete && self.fires_replaced(w))
            {
                let sets = w.sets().filter(|_| event == TrigEvent::Update);
                let sets = sets.map(|s| s.as_slice());
                self.validate_triggers(w.table.as_slice(), event, sets, w.hands(event), arena)?;
            }
        }
        Ok(())
    }

    /// The writes of the foreign-key actions that write `w` of this
    /// database may run, each to be checked once.
    #[cfg(feature = "foreign_keys")]
    fn check_actions(&self, w: &Check, seen: &mut AVec<AVec<u8>>, work: &mut AVec<Check>) {
        if !self.prag.foreign_keys {
            return;
        }
        let table = w.table.as_slice();
        let cols = w.assigned.as_ref().map(|a| a.as_slice());
        let mut acts = AVec::new();
        if let Some(sets) = w.sets() {
            acts = self.fk_action_writes(table, Some(sets.as_slice()));
        }
        if w.event == TrigEvent::Delete || self.table_replaces(table, w.conflict, cols) {
            for a in self.fk_action_writes(table, None) {
                acts.push(a);
            }
        }
        for (child, event, cols) in acts {
            // (Which columns an action sets is its key's.)
            let mut key = AVec::new();
            key.push(0xfe);
            key.extend_from_slice(&w.db.to_le_bytes());
            key.push(u8::from(event == TrigEvent::Delete));
            for n in core::iter::once(&child).chain(cols.iter().flat_map(|c| c.iter())) {
                key.extend_from_slice(n.as_slice());
                key.push(0);
            }
            if seen.iter().any(|k| k.as_slice() == key.as_slice()) {
                continue;
            }
            seen.push(key);
            work.push(Check {
                db: w.db,
                table: child,
                event,
                assigned: cols,
                columns: None,
                upsert: None,
                conflict: ConflictAction::Abort,
                passes: (event == TrigEvent::Update).then_some(ConflictAction::Abort),
                deep: true,
            });
        }
    }

    async fn validate_one(
        &mut self,
        mut w: Check,
        seen: &mut AVec<AVec<u8>>,
        work: &mut AVec<Check>,
        arena: &Arena,
    ) -> Result<(), S::Error> {
        let tc = self.temp.as_deref();
        let runs = match (w.db, tc) {
            (XDB_TEMP, Some(c)) => c.upsert_runs(w.table.as_slice(), w.columns.as_ref()),
            _ => {
                let a = self.attached.as_slice().get(w.db);
                let c = a.map_or(&*self, |a| &*a.conn);
                c.upsert_runs(w.table.as_slice(), w.columns.as_ref())
            }
        };
        if !runs {
            w.upsert = None;
        }
        #[cfg(feature = "foreign_keys")]
        if let XDB_TEMP = w.db {
            if let Some(c) = tc {
                c.check_actions(&w, seen, work);
            }
        } else {
            let a = self.attached.as_slice().get(w.db);
            let c = a.map_or(&*self, |a| &*a.conn);
            c.check_actions(&w, seen, work);
        }
        let found = match w.db {
            XDB_TEMP => {
                let Some(c) = tc else { return Ok(()) };
                if w.deep {
                    c.validate_write(&w, arena)
                        .map_err(super::super::temp::mem_err)?;
                }
                check_trigs(c, None, &w, seen, arena).map_err(super::super::temp::mem_err)?
            }
            _ => {
                let c = match self.attached.as_slice().get(w.db) {
                    Some(a) => &*a.conn,
                    None => &*self,
                };
                if w.deep {
                    // (Its stack is empty: see below.)
                    c.validate_write(&w, arena)?;
                }
                check_trigs(c, tc, &w, seen, arena)?
            }
        };
        let Some((tg, trigs)) = found else {
            return Ok(());
        };
        let mut nulls = AVec::new();
        for _ in tg.names.iter() {
            nulls.push(OwnedValue::Null);
        }
        let subs = crate::query::Subs::default();
        let row = crate::sql::trig::RowRef {
            vals: nulls.as_slice(),
            rowid: 0,
            subs: &subs,
        };
        for t in trigs.iter() {
            let nested = Nested::new(
                &tg,
                &crate::sql::trig::Binding {
                    names: &[],
                    colls: &[],
                    alias: None,
                    view: false,
                    new: (t.event != TrigEvent::Delete).then_some(row),
                    old: (t.event != TrigEvent::Insert).then_some(row),
                },
            );
            // (What its statements run under.)
            let force = w.hands(t.event);
            for (when, a, b) in spans(t.when, t.steps.as_slice()).iter() {
                let text = step_text(t.sql.as_slice(), *when, *a, *b);
                if t.foreign {
                    let Ok(sql) = core::str::from_utf8(text.as_slice()) else {
                        return Err(Error::Unsupported);
                    };
                    // (Prepared as a program's: `RAISE()` parses, and
                    // this check does not start over.)
                    let outer = self.trig.nested.replace(Rc::clone(&nested));
                    let outer_force = core::mem::replace(&mut self.trig.force, force);
                    self.trig.stack.push(copy_vec(b"\xff"));
                    let prep: Prep<'_, '_, S> = Box::pin(self.prepare(sql));
                    let r = prep.await.err();
                    self.trig.stack.pop();
                    self.trig.nested = outer;
                    self.trig.force = outer_force;
                    if let Some(e) = r
                        && !value_error(&e)
                    {
                        return Err(e);
                    }
                }
                // What the statement writes, in turn.
                let ckpt = arena.checkpoint();
                let next = crate::sql::parser::parse_trigger_step_tokens::<S::Error>(
                    text.as_slice(),
                    arena,
                    {
                        let mut l = self.lim();
                        l.temp_trigger = true;
                        l
                    },
                )
                .ok()
                .and_then(|(ast, toks)| {
                    let mut c = check_of(&ast, arena, w.db)?;
                    if let Some(f) = force
                        && c.event != TrigEvent::Delete
                    {
                        c.conflict = f;
                        c.passes = force;
                    }
                    if t.foreign {
                        c.db = self.target_db(&ast, toks.as_slice(), c.table.as_slice(), arena)?;
                        c.deep = true;
                    }
                    Some(c)
                });
                arena.rewind(ckpt);
                if let Some(c) = next {
                    work.push(c);
                }
            }
        }
        Ok(())
    }

    /// The database a program statement's write target `name` is in.
    fn target_db(
        &self,
        ast: &Ast,
        toks: &[crate::sql::lexer::Token],
        name: &[u8],
        arena: &Arena,
    ) -> Option<usize> {
        use super::super::attach::Loc;
        let (h, ..) = write_shape(ast)?;
        let q = super::super::temp::tok_index(toks, h)
            .and_then(|i| super::super::attach::schema_tok(toks, i))
            .and_then(|k| super::super::attach::ident(toks, k, arena));
        match self.locate(q, name, false).ok()? {
            Loc::Main => Some(XDB_MAIN),
            Loc::Temp => Some(XDB_TEMP),
            Loc::Att(i) => Some(i),
            Loc::Nowhere => None,
        }
    }
}

impl<S: Storage> Connection<S> {
    /// `nest_may_abort` for a statement (`sql`, of `db`) whose
    /// triggers reach across databases, on main's connection.
    pub(super) fn cross_may_abort(&self, sql: &[u8], ast: &Ast, db: usize, arena: &Arena) -> bool {
        let Some(mut walk) = super::AbortWalk::new::<S::Error>(sql, ast, db, arena) else {
            return true;
        };
        let tc = self.temp.as_deref();
        // A statement of a TEMP trigger, and the database it writes.
        let mut parse = |step: &[u8]| {
            let mut lim = self.lim();
            lim.temp_trigger = true;
            let (ast, toks) =
                crate::sql::parser::parse_trigger_step_tokens::<S::Error>(step, arena, lim).ok()?;
            let db = match write_shape(&ast) {
                Some((t, ..)) => {
                    let name = copy_vec(handle_bytes(arena, t));
                    self.target_db(&ast, toks.as_slice(), name.as_slice(), arena)?
                }
                None => XDB_MAIN,
            };
            Some((db, ast))
        };
        while let Some((db, w)) = walk.work.pop() {
            let own = match db {
                XDB_TEMP => tc.map(|c| (c.db_id, c.write_may_abort(&w, db, &mut walk, arena))),
                XDB_MAIN => Some((self.db_id, self.write_may_abort(&w, db, &mut walk, arena))),
                i => self.attached.as_slice().get(i).map(|a| {
                    (
                        a.conn.db_id,
                        a.conn.write_may_abort(&w, db, &mut walk, arena),
                    )
                }),
            };
            let Some((on, false)) = own else {
                return true;
            };
            let Some(tc) = tc else { continue };
            let ca = &tc.catalog_arena;
            let table = w.0.as_slice();
            let own = tc
                .catalog
                .triggers_on(ca, table)
                .filter(|t| db == XDB_TEMP && t.cross);
            for t in tc.catalog.foreign_on(ca, table, on).chain(own) {
                if (t.event == w.1 || (walk.replace && t.event == TrigEvent::Delete))
                    && walk.program::<S::Error>((XDB_TEMP, t), ca, arena, &mut parse)
                {
                    return true;
                }
            }
        }
        false
    }
}

impl<S: Storage> Statement<'_, S> {
    /// Whether this statement, which another database ran and which
    /// failed there with `e`, keeps its changes: a trigger depth
    /// failure only in an explicit transaction, and when nothing in
    /// the nest may ABORT (`Statement::trigger_failed`).
    fn keeps_depth(&self, e: &Error<S::Error>) -> bool {
        if !matches!(
            e,
            Error::Schema {
                kind: SchemaKind::TriggerDepth
            }
        ) {
            return true;
        }
        let (sql, db) = match &self.plan {
            Plan::Temp { sql, .. } => (sql.as_slice(), XDB_TEMP),
            Plan::Att(p) => (p.sql(), p.db()),
            _ => return false,
        };
        let arena = Arena::new(
            Scope::Statement,
            self.conn.cfg.stmt_init,
            self.conn.cfg.stmt_max,
        )
        .with_functions(&self.conn.env.notes);
        self.conn.explicit_txn
            && crate::sql::parser::parse::<S::Error>(sql, &arena, self.conn.lim())
                .is_ok_and(|ast| !self.conn.cross_may_abort(sql, &ast, db, &arena))
    }

    /// A routed program statement failed with `e` on this (the TEMP or
    /// an attached) database: its resolution, as `run_step` notes a
    /// program statement's.
    pub(in crate::session) fn note_program_failure(&mut self, e: &Error<S::Error>) {
        if !self.conn.in_trigger() {
            return;
        }
        let rb = self.resolves_rollback(e);
        let c = self.fail_act.get().or(ast_conflict(&self.ast));
        self.conn.note_failure(e, c, rb);
    }

    /// The end, on main, of a top-level write that ran on the TEMP or
    /// an attached database (`r`) and may have fired programs across
    /// databases: main commits or undoes its part, and in autocommit
    /// every file commits together. The databases that joined end
    /// with the step (`xdb_end`). `keep`: it failed and kept its
    /// changes (OR FAIL, or the trigger depth limit, `keeps_depth`). A
    /// write that fails only here changed nothing
    /// (`changes()` 0), but its programs' counts stay in
    /// `total_changes()`, as on the pin.
    pub(in crate::session) async fn cross_end(
        &mut self,
        r: Result<(), S::Error>,
        keep: bool,
    ) -> Result<(), S::Error> {
        let keep = keep && r.as_ref().err().is_none_or(|e| self.keeps_depth(e));
        let mut end = Ok(());
        if r.is_ok() || keep {
            #[cfg(feature = "foreign_keys")]
            {
                end = self.fk_end();
            }
            if end.is_ok() && !self.conn.explicit_txn {
                // (What the commit writes into full-text shadow tables
                // is not what the statement changed.)
                let env = &self.conn.env;
                let (last, changes) = (env.last_rowid.get(), env.changes.get());
                end = auto_commit_all!(self.conn);
                let env = &self.conn.env;
                env.last_rowid.set(last);
                env.changes.set(changes);
            }
        }
        if end.is_err() {
            let env = &self.conn.env;
            let n = env.changes.replace(0);
            env.total_changes
                .set(env.total_changes.get().saturating_sub(n));
        }
        match (r, end) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(e), Ok(())) if keep => {
                self.keep_stmt();
                Err(e)
            }
            (_, Err(e)) | (Err(e), _) => {
                abort_write!(self, &e);
                Err(e)
            }
        }
    }
}
