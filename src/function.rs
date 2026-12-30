//! Application-defined SQL functions (`functions`): what the pin's
//! `sqlite3_create_function_v2()` and
//! `sqlite3_create_window_function()` register, as Rust closures and
//! traits.
//!
//! [`Connection::create_scalar_function`](crate::Connection::create_scalar_function),
//! [`create_aggregate_function`](crate::Connection::create_aggregate_function)
//! and
//! [`create_window_function`](crate::Connection::create_window_function)
//! put a function in the connection's registry, which its TEMP and
//! attached databases share. The resolver looks there before the
//! built-in functions, by the pin's `sqlite3FindFunction` rules: a
//! function registered for exactly the call's argument count wins
//! over one registered for any count (-1), and either wins over a
//! built-in function that takes the call.
//!
//! A resolved call holds a [`UserFn`] (the function's slot in the
//! registry), and the evaluator finds the closure through the
//! connection state it reads anyway (`query::Ctx`).

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use crate::arena::AVec;
use crate::error::{Notes, ResultCode, SchemaKind};
use crate::record::{OwnedValue, Value};
use crate::sql::eq_ci;

/// The most arguments a function may be registered for (the pin's
/// `SQLITE_MAX_FUNCTION_ARG`).
pub const MAX_ARGS: i32 = 1000;

/// The longest function name, in bytes.
pub const MAX_NAME: usize = 255;

/// What the planner and the schema may assume of a function (the
/// pin's `SQLITE_DETERMINISTIC`, `SQLITE_DIRECTONLY` and
/// `SQLITE_INNOCUOUS`). Combine them with `|`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FunctionFlags(u8);

impl FunctionFlags {
    /// No promise: the function may answer differently on each call,
    /// so indexes and generated columns may not use it.
    pub const NONE: Self = Self(0);
    /// The same arguments always give the same result within a
    /// statement. Required for an index or a generated column.
    pub const DETERMINISTIC: Self = Self(1);
    /// Only statements the application itself prepares may call the
    /// function: never a view, trigger, CHECK, DEFAULT, generated
    /// column or index of the database file. Use it for a function
    /// with side effects, or one that reveals something a crafted
    /// database file should not reach.
    pub const DIRECT_ONLY: Self = Self(2);
    /// The function has no side effects and reveals nothing but what
    /// its arguments hold. With `PRAGMA trusted_schema` off
    /// (`pragma_settings`), the database file's schema may call only
    /// functions with this flag.
    pub const INNOCUOUS: Self = Self(4);

    /// Whether every flag of `other` is set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl core::ops::BitOr for FunctionFlags {
    type Output = Self;
    fn bitor(self, o: Self) -> Self {
        Self(self.0 | o.0)
    }
}

/// Why a function failed: the statement stops with this result code
/// and message, as after the pin's `sqlite3_result_error()` and
/// `sqlite3_result_error_code()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionError {
    code: ResultCode,
    message: Option<String>,
}

impl FunctionError {
    /// A failure with `code`, whose message is the code's own text
    /// (`sqlite3_result_error_code`).
    #[must_use]
    pub const fn from_code(code: ResultCode) -> Self {
        Self {
            code,
            message: None,
        }
    }

    /// A failure with `code` and `message`.
    #[must_use]
    pub fn new(code: ResultCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: Some(message.into()),
        }
    }

    /// The result code.
    #[must_use]
    pub const fn code(&self) -> ResultCode {
        self.code
    }

    /// The message: the one given, else the code's text.
    #[must_use]
    pub fn message(&self) -> &str {
        self.message
            .as_deref()
            .unwrap_or_else(|| self.code.description())
    }

    /// The error a statement returns for this failure, its message
    /// kept in `notes`.
    fn raise(&self, notes: &Notes) -> SchemaKind {
        // (A failure is never `SQLITE_OK`.)
        let code = if self.code.get() == 0 {
            ResultCode::ERROR
        } else {
            self.code
        };
        let kind = SchemaKind::Function { code };
        notes.note(kind, &[self.message().as_bytes()]);
        kind
    }
}

impl From<&str> for FunctionError {
    /// `SQLITE_ERROR` with this message (`sqlite3_result_error`).
    fn from(m: &str) -> Self {
        Self::new(ResultCode::ERROR, m)
    }
}

impl From<String> for FunctionError {
    fn from(m: String) -> Self {
        Self::new(ResultCode::ERROR, m)
    }
}

impl core::fmt::Display for FunctionError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.message())
    }
}

impl core::error::Error for FunctionError {}

/// One call of an application-defined function: its arguments, and
/// the subtypes that travel beside them.
#[derive(Debug)]
pub struct Context<'a> {
    args: &'a [OwnedValue],
    subtypes: &'a [u8],
    result_subtype: Cell<u8>,
}

impl<'a> Context<'a> {
    fn new(args: &'a [OwnedValue], subtypes: &'a [u8]) -> Self {
        Self {
            args,
            subtypes,
            result_subtype: Cell::new(0),
        }
    }

    /// The arguments (none in an aggregate's `value` and `finish`).
    #[must_use]
    pub const fn args(&self) -> &'a [OwnedValue] {
        self.args
    }

    /// Argument `i`, counted from 0; NULL past the last one.
    #[must_use]
    pub fn arg(&self, i: usize) -> Value<'a> {
        self.args.get(i).map_or(Value::Null, OwnedValue::as_value)
    }

    /// Argument `i` as an integer, converted as the pin's
    /// `sqlite3_value_int64()` does (NULL is 0).
    #[must_use]
    pub fn int(&self, i: usize) -> i64 {
        self.args.get(i).map_or(0, crate::func::int64_value)
    }

    /// Argument `i` as a real, converted as the pin's
    /// `sqlite3_value_double()` does (NULL is 0.0).
    #[must_use]
    pub fn real(&self, i: usize) -> f64 {
        self.args.get(i).map_or(0.0, crate::func::real_value)
    }

    /// Argument `i` as text, converted as the pin's
    /// `sqlite3_value_text()` does; `None` for NULL. Bytes that are
    /// not UTF-8 become U+FFFD ([`arg`](Self::arg) has the bytes).
    #[must_use]
    pub fn text(&self, i: usize) -> Option<String> {
        let t = crate::query::to_text(self.args.get(i)?)?;
        Some(String::from_utf8_lossy(t.as_slice()).into_owned())
    }

    /// Argument `i`'s subtype (`sqlite3_value_subtype()`): 74 (`J`)
    /// for a JSON function's text, what another application function
    /// set, else 0.
    #[must_use]
    pub fn subtype(&self, i: usize) -> u8 {
        self.subtypes.get(i).copied().unwrap_or(0)
    }

    /// Give a scalar function's result a subtype
    /// (`sqlite3_result_subtype()`), which the function it is an
    /// argument of can read: 74 (`J`) makes the JSON functions take
    /// the text as JSON.
    pub fn set_result_subtype(&self, subtype: u8) {
        self.result_subtype.set(subtype);
    }
}

/// The running state of an application-defined aggregate function,
/// one value per group.
pub trait Aggregate {
    /// Take in one row (`xStep`).
    ///
    /// # Errors
    /// Ends the statement.
    fn step(&mut self, ctx: &Context<'_>) -> Result<(), FunctionError>;

    /// The aggregate's result (`xFinal`). A group without rows is
    /// finished without a step. When the statement fails first, the
    /// state is dropped unfinished. After an OVER clause this only ends
    /// the state: the results came from [`WindowAggregate::value`], and
    /// this one, or an error, is not used.
    ///
    /// # Errors
    /// Ends the statement.
    fn finish(self, ctx: &Context<'_>) -> Result<OwnedValue, FunctionError>;
}

/// An aggregate that also runs as a window function (`f(...) OVER
/// (...)`), one value per partition.
pub trait WindowAggregate: Aggregate {
    /// Take back the oldest row still in the frame (`xInverse`);
    /// `ctx` holds the arguments it was stepped with.
    ///
    /// # Errors
    /// Ends the statement.
    fn inverse(&mut self, ctx: &Context<'_>) -> Result<(), FunctionError>;

    /// The result over the rows now in the frame (`xValue`).
    ///
    /// # Errors
    /// Ends the statement.
    fn value(&mut self, ctx: &Context<'_>) -> Result<OwnedValue, FunctionError>;
}

type Scalar = dyn Fn(&Context<'_>) -> Result<OwnedValue, FunctionError>;

/// `Aggregate` / `WindowAggregate` behind a pointer.
#[cfg_attr(not(feature = "window"), allow(dead_code))]
pub(crate) trait State {
    fn step(&mut self, ctx: &Context<'_>) -> Result<(), FunctionError>;
    fn inverse(&mut self, ctx: &Context<'_>) -> Result<(), FunctionError>;
    fn value(&mut self, ctx: &Context<'_>) -> Result<OwnedValue, FunctionError>;
    fn finish(self: Box<Self>, ctx: &Context<'_>) -> Result<OwnedValue, FunctionError>;
}

struct Plain<A>(A);

impl<A: Aggregate> State for Plain<A> {
    fn step(&mut self, ctx: &Context<'_>) -> Result<(), FunctionError> {
        self.0.step(ctx)
    }
    // (The resolver refuses OVER on a plain aggregate.)
    fn inverse(&mut self, _: &Context<'_>) -> Result<(), FunctionError> {
        Err(FunctionError::from_code(ResultCode::MISUSE))
    }
    fn value(&mut self, _: &Context<'_>) -> Result<OwnedValue, FunctionError> {
        Err(FunctionError::from_code(ResultCode::MISUSE))
    }
    fn finish(self: Box<Self>, ctx: &Context<'_>) -> Result<OwnedValue, FunctionError> {
        self.0.finish(ctx)
    }
}

struct Windowed<A>(A);

impl<A: WindowAggregate> State for Windowed<A> {
    fn step(&mut self, ctx: &Context<'_>) -> Result<(), FunctionError> {
        self.0.step(ctx)
    }
    fn inverse(&mut self, ctx: &Context<'_>) -> Result<(), FunctionError> {
        self.0.inverse(ctx)
    }
    fn value(&mut self, ctx: &Context<'_>) -> Result<OwnedValue, FunctionError> {
        self.0.value(ctx)
    }
    fn finish(self: Box<Self>, ctx: &Context<'_>) -> Result<OwnedValue, FunctionError> {
        self.0.finish(ctx)
    }
}

/// What a registry slot runs.
#[derive(Clone)]
#[allow(clippy::type_complexity)]
pub(crate) enum Body {
    Scalar(Rc<Scalar>),
    Aggregate(Rc<dyn Fn() -> Box<dyn State>>),
    Window(Rc<dyn Fn() -> Box<dyn State>>),
    /// Removed: the pin keeps the entry, which still hides a built-in
    /// function of the name and argument count.
    Removed,
}

impl Body {
    pub(crate) fn scalar<F, T>(f: F) -> Self
    where
        F: Fn(&Context<'_>) -> Result<T, FunctionError> + 'static,
        T: Into<OwnedValue>,
    {
        Self::Scalar(Rc::new(move |c| f(c).map(Into::into)))
    }

    pub(crate) fn aggregate<A: Aggregate + 'static>(init: impl Fn() -> A + 'static) -> Self {
        Self::Aggregate(Rc::new(move || Box::new(Plain(init()))))
    }

    pub(crate) fn window<A: WindowAggregate + 'static>(init: impl Fn() -> A + 'static) -> Self {
        Self::Window(Rc::new(move || Box::new(Windowed(init()))))
    }
}

struct Def {
    name: AVec<u8>,
    nargs: i32,
    flags: FunctionFlags,
    body: Body,
}

/// A registered function, as a resolved call names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserFn {
    slot: u32,
    flags: FunctionFlags,
}

impl UserFn {
    pub(crate) const fn flags(self) -> FunctionFlags {
        self.flags
    }

    pub(crate) const fn deterministic(self) -> bool {
        self.flags.contains(FunctionFlags::DETERMINISTIC)
    }
}

/// What a registered function is called as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shape {
    Scalar,
    Aggregate,
    Window,
}

/// What the registry says of a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Found {
    /// No registered function takes it: the built-in ones may.
    No,
    Fn(UserFn, Shape),
    /// The matching function was removed.
    Removed,
}

/// What `Registry::each` calls: name, argument count, shape, flags.
#[cfg(feature = "pragma_lists")]
pub(crate) type Each<'x> = dyn FnMut(&[u8], i32, Shape, FunctionFlags) + 'x;

/// Whether the pin registers a placeholder for `name` with exactly `n`
/// arguments (`sqlite3_overload_function`), which a function for any
/// number of arguments does not hide.
pub(crate) fn overloaded(name: &[u8], n: usize) -> bool {
    #[cfg(feature = "fts4")]
    if (n == 1 && (eq_ci(name, b"offsets") || eq_ci(name, b"optimize")))
        || ((n == 1 || n == 2) && eq_ci(name, b"matchinfo"))
    {
        return true;
    }
    n == 2 && eq_ci(name, b"match")
}

/// A connection's application-defined functions, and how many times
/// they changed.
#[derive(Default)]
pub(crate) struct Registry(RefCell<Vec<Def>>, Cell<u32>);

impl Registry {
    /// Register `body` as `name` for `nargs` arguments (-1: any
    /// number), replacing a function registered for the same.
    pub(crate) fn set(
        &self,
        name: &str,
        nargs: i32,
        flags: FunctionFlags,
        body: Body,
    ) -> Result<(), SchemaKind> {
        if name.len() > MAX_NAME || !(-1..=MAX_ARGS).contains(&nargs) {
            return Err(SchemaKind::FunctionDefinition);
        }
        let mut defs = self
            .0
            .try_borrow_mut()
            .map_err(|_| SchemaKind::FunctionDefinition)?;
        if let Some(d) = defs
            .iter_mut()
            .find(|d| d.nargs == nargs && eq_ci(d.name.as_slice(), name.as_bytes()))
        {
            d.flags = flags;
            d.body = body;
        } else if !matches!(body, Body::Removed) {
            let mut n = AVec::new();
            n.extend_from_slice(name.as_bytes());
            defs.push(Def {
                name: n,
                nargs,
                flags,
                body,
            });
        }
        self.1.set(self.1.get().wrapping_add(1));
        Ok(())
    }

    /// How many times they changed.
    pub(crate) const fn changes(&self) -> u32 {
        self.1.get()
    }

    /// The function a call of `name` with `n` arguments runs. One
    /// registered for any number does not stand for a function that
    /// full-text tables overload at that count (`overloaded`).
    pub(crate) fn find(&self, name: &[u8], n: usize) -> Found {
        let Ok(defs) = self.0.try_borrow() else {
            return Found::No;
        };
        let over = overloaded(name, n);
        let mut best: Option<(usize, &Def)> = None;
        for (i, d) in defs.iter().enumerate() {
            let exact = usize::try_from(d.nargs) == Ok(n);
            if (exact || (d.nargs < 0 && best.is_none() && !over)) && eq_ci(d.name.as_slice(), name)
            {
                best = Some((i, d));
                if exact {
                    break;
                }
            }
        }
        let Some((i, d)) = best else {
            return Found::No;
        };
        let shape = match d.body {
            Body::Scalar(_) => Shape::Scalar,
            Body::Aggregate(_) => Shape::Aggregate,
            Body::Window(_) => Shape::Window,
            Body::Removed => return Found::Removed,
        };
        u32::try_from(i).map_or(Found::No, |slot| {
            Found::Fn(
                UserFn {
                    slot,
                    flags: d.flags,
                },
                shape,
            )
        })
    }

    /// Whether a function of the name is registered, for any
    /// argument count.
    pub(crate) fn named(&self, name: &[u8]) -> bool {
        self.0.try_borrow().is_ok_and(|v| {
            v.iter()
                .any(|d| !matches!(d.body, Body::Removed) && eq_ci(d.name.as_slice(), name))
        })
    }

    /// Whether every function registered as `name` is an aggregate;
    /// `None` when none is registered.
    #[cfg(feature = "triggers")]
    pub(crate) fn only_aggregates(&self, name: &[u8]) -> Option<bool> {
        let defs = self.0.try_borrow().ok()?;
        let mut all = None;
        for d in defs.iter().filter(|d| eq_ci(d.name.as_slice(), name)) {
            match d.body {
                Body::Scalar(_) => return Some(false),
                Body::Aggregate(_) | Body::Window(_) => all = Some(true),
                Body::Removed => {}
            }
        }
        all
    }

    /// Whether a call of `name` with `n` arguments is no constant: it
    /// runs a registered aggregate, or a function that is not
    /// deterministic.
    pub(crate) fn varies(&self, name: &[u8], n: usize) -> bool {
        match self.find(name, n) {
            Found::Fn(f, s) => s != Shape::Scalar || !f.deterministic(),
            Found::No | Found::Removed => false,
        }
    }

    /// Whether a call of `name` with `n` arguments runs a registered
    /// aggregate.
    pub(crate) fn aggregate(&self, name: &[u8], n: usize) -> Option<bool> {
        match self.find(name, n) {
            Found::Fn(_, s) => Some(s != Shape::Scalar),
            Found::No | Found::Removed => None,
        }
    }

    /// The name `f` was registered under.
    #[cfg(any(feature = "explain", feature = "fts5"))]
    pub(crate) fn name(&self, f: UserFn) -> AVec<u8> {
        self.0
            .try_borrow()
            .ok()
            .and_then(|v| Some(v.get(usize::try_from(f.slot).ok()?)?.name.clone()))
            .unwrap_or_default()
    }

    fn body(&self, f: UserFn) -> Body {
        self.0
            .try_borrow()
            .ok()
            .and_then(|v| Some(v.get(usize::try_from(f.slot).ok()?)?.body.clone()))
            .unwrap_or(Body::Removed)
    }

    /// Call each registered function, newest name first, as `PRAGMA
    /// function_list` shows them.
    #[cfg(feature = "pragma_lists")]
    pub(crate) fn each(&self, f: &mut Each<'_>) {
        let Ok(v) = self.0.try_borrow() else {
            return;
        };
        for d in v.iter().rev() {
            let shape = match d.body {
                Body::Scalar(_) => Shape::Scalar,
                Body::Aggregate(_) => Shape::Aggregate,
                Body::Window(_) => Shape::Window,
                Body::Removed => continue,
            };
            f(d.name.as_slice(), d.nargs, shape, d.flags);
        }
    }
}

/// A function's result as the pin stores it: a NaN is NULL, and a
/// string or blob has its length limit.
fn result(v: OwnedValue, notes: &Notes) -> Result<OwnedValue, SchemaKind> {
    match &v {
        OwnedValue::Real(r) if r.is_nan() => Ok(OwnedValue::Null),
        OwnedValue::Text(t) | OwnedValue::Blob(t) if t.len() > crate::func::MAX_LENGTH => {
            Err(FunctionError::from_code(ResultCode::TOOBIG).raise(notes))
        }
        _ => Ok(v),
    }
}

/// The state's own misuse: a slot that no longer holds what the call
/// resolved to (no statement outlives a registration, so none does).
fn gone(notes: &Notes) -> SchemaKind {
    FunctionError::from_code(ResultCode::MISUSE).raise(notes)
}

/// Run a scalar function: its result and the result's subtype.
pub(crate) fn call(
    f: UserFn,
    args: &[OwnedValue],
    subtypes: &[u8],
    notes: &Notes,
) -> Result<(OwnedValue, u8), SchemaKind> {
    let Body::Scalar(run) = notes.functions.body(f) else {
        return Err(gone(notes));
    };
    let ctx = Context::new(args, subtypes);
    let v = run(&ctx).map_err(|e| e.raise(notes))?;
    Ok((result(v, notes)?, ctx.result_subtype.get()))
}

/// A running aggregate or window function.
pub(crate) struct Running<'a> {
    state: Box<dyn State>,
    notes: &'a Notes,
}

impl<'a> Running<'a> {
    pub(crate) fn new(f: UserFn, notes: &'a Notes) -> Result<Self, SchemaKind> {
        match notes.functions.body(f) {
            Body::Aggregate(init) | Body::Window(init) => Ok(Self {
                state: init(),
                notes,
            }),
            Body::Scalar(_) | Body::Removed => Err(gone(notes)),
        }
    }

    pub(crate) fn step(&mut self, args: &[OwnedValue]) -> Result<(), SchemaKind> {
        self.state
            .step(&Context::new(args, &[]))
            .map_err(|e| e.raise(self.notes))
    }

    #[cfg(feature = "window")]
    pub(crate) fn inverse(&mut self, args: &[OwnedValue]) -> Result<(), SchemaKind> {
        self.state
            .inverse(&Context::new(args, &[]))
            .map_err(|e| e.raise(self.notes))
    }

    #[cfg(feature = "window")]
    pub(crate) fn value(&mut self) -> Result<OwnedValue, SchemaKind> {
        let v = self
            .state
            .value(&Context::new(&[], &[]))
            .map_err(|e| e.raise(self.notes))?;
        result(v, self.notes)
    }

    pub(crate) fn finish(self) -> Result<OwnedValue, SchemaKind> {
        let v = self
            .state
            .finish(&Context::new(&[], &[]))
            .map_err(|e| e.raise(self.notes))?;
        result(v, self.notes)
    }
}

impl From<i64> for OwnedValue {
    fn from(v: i64) -> Self {
        Self::Integer(v)
    }
}

impl From<bool> for OwnedValue {
    /// 1 or 0, SQL's truth values.
    fn from(v: bool) -> Self {
        Self::Integer(i64::from(v))
    }
}

impl From<f64> for OwnedValue {
    fn from(v: f64) -> Self {
        Self::Real(v)
    }
}

impl From<&str> for OwnedValue {
    fn from(v: &str) -> Self {
        let mut t = AVec::new();
        t.extend_from_slice(v.as_bytes());
        Self::Text(t)
    }
}

impl From<String> for OwnedValue {
    fn from(v: String) -> Self {
        Self::from(v.as_str())
    }
}

impl From<&[u8]> for OwnedValue {
    fn from(v: &[u8]) -> Self {
        let mut b = AVec::new();
        b.extend_from_slice(v);
        Self::Blob(b)
    }
}

impl From<Vec<u8>> for OwnedValue {
    fn from(v: Vec<u8>) -> Self {
        Self::from(v.as_slice())
    }
}

impl<T: Into<Self>> From<Option<T>> for OwnedValue {
    /// `None` is NULL.
    fn from(v: Option<T>) -> Self {
        v.map_or(Self::Null, Into::into)
    }
}
