//! `(apply f a b … tail)`: the one implementation every tier shares.
//!
//! The final argument of `apply` may be infinite, so it is never collected up
//! front.  What the callee accepts decides how much of it is realized:
//!
//! - A Clojure function (tree walked, IR, JIT or AOT compiled) realizes at most
//!   `n + 1` elements, prefix arguments included, where `n` is the larger of
//!   its variadic arity's required count and its widest fixed arity.  If more
//!   remain, the variadic arity receives the rest of the seq itself as its
//!   rest parameter; with no variadic arity the call is an arity error.
//! - Keywords, maps, sets and vectors take at most two arguments.
//! - A native function with a fixed arity realizes one element past it.  A
//!   variadic native receives a `&[Value]` and so collects everything, except
//!   `clojure.core/concat`, which is built lazily here, and `=`, `==`, `<`,
//!   `>`, `<=` and `>=`, which stop at the first pair that fails.
//!
//! Packed arguments are `(fixed…, rest)`: the shape a variadic arity is
//! compiled with, and the shape `recur` supplies.

use cljrs_gc::GcPtr;
use cljrs_value::{Arity, CljxCons, CljxFn, LazySeq, NativeFn, Thunk, Value, ValueResult};

use crate::builtins::builtins::{builtin_first, builtin_rest, builtin_seq, value_to_seq};
use crate::env::apply::{apply_value, apply_value_with_tail, call_native_packed};
use crate::env::env::Env;
use crate::env::error::{EvalError, EvalResult, value_error_to_eval_error};
use crate::env::gc_roots::{root_value, root_values};
use crate::interp::apply::select_arity;

/// Keywords, maps and sets take a key and an optional default.
const LOOKUP_MAX_ARGS: usize = 2;

/// What is left to do once enough of the argument seq has been realized.
///
/// The call itself is made by [`apply_to_seq`] after the walking has returned,
/// so that recursion through `apply` costs no more stack than it must.
enum Call {
    /// `apply_value` with exactly these arguments.
    Flat(Value, Vec<Value>),
    /// Enter a variadic arity with `(fixed…, rest)`.
    Packed(Value, Vec<Value>),
    /// Dispatch a protocol fn or multimethod on these arguments, with more to
    /// follow in the seq.
    Dispatch(Value, Vec<Value>, Value),
    /// The result needed no call.
    Done(Value),
}

/// Apply `callee` to the arguments in `args`, the last of which is the seq of
/// remaining arguments: `args` is `[a, b, tail]` for `(apply callee a b tail)`.
pub fn apply_to_seq(callee: &Value, mut args: Vec<Value>, env: &mut Env) -> EvalResult {
    let tail = args.pop().unwrap_or(Value::Nil);
    let _callee_root = root_value(callee);
    let call = match callee {
        Value::WithMeta(inner, _) => {
            args.push(tail);
            return apply_to_seq(inner, args, env);
        }
        Value::Var(var) => {
            let inner = crate::env::dynamics::deref_var(var).ok_or_else(|| {
                EvalError::Runtime(format!(
                    "unbound var {}/{} used as function",
                    var.get().namespace,
                    var.get().name,
                ))
            })?;
            args.push(tail);
            return apply_to_seq(&inner, args, env);
        }
        Value::BoundFn(bound) => {
            let bound = bound.get();
            let _guard = crate::env::dynamics::push_frame(bound.captured_bindings.clone());
            args.push(tail);
            return apply_to_seq(&bound.wrapped, args, env);
        }
        _ => prepare(callee, args, tail, env)?,
    };
    match call {
        Call::Flat(callee, args) => apply_value(&callee, args, env),
        Call::Packed(callee, args) => match &callee {
            // The callee roots the vector before its first safepoint.
            Value::Fn(f) => env.globals.clone().call_cljrs_fn_packed(f.get(), args, env),
            Value::NativeFunction(nf) => call_native_packed(&callee, nf.get(), args, env),
            other => Err(EvalError::NotCallable(other.type_name().to_string())),
        },
        Call::Dispatch(callee, args, rest) => apply_value_with_tail(&callee, args, rest, env),
        Call::Done(value) => Ok(value),
    }
}

/// Realize as much of `tail` as `callee` needs to choose what to call.
fn prepare(
    callee: &Value,
    prefix: Vec<Value>,
    tail: Value,
    env: &mut Env,
) -> Result<Call, EvalError> {
    // Realizing the tail can run compiled thunks, which call back through the
    // eval context, and can collect while `env`'s locals are still live.
    let _env_root = crate::env::gc_roots::push_env_root(env);
    let _context = crate::env::callback::scoped_eval_context(env);
    // It runs Clojure code, which can also report cancellation or gas
    // exhaustion by unwinding.
    cljrs_value::realization::catch_value(|| {
        cljrs_value::parking::catch_cancelled(|| dispatch(callee, prefix, tail, env))
    })
    .and_then(|caught| caught)
    .unwrap_or_else(|error| Err(value_error_to_eval_error(error)))
}

/// `prefix` and `tail` are not rooted here: they move into the branches, and
/// whichever realizes Clojure code roots what it then holds.  Keeping no extra
/// root also lets a callee release the head of a long seq.
fn dispatch(
    callee: &Value,
    prefix: Vec<Value>,
    tail: Value,
    env: &mut Env,
) -> Result<Call, EvalError> {
    let flat = |args| Call::Flat(callee.clone(), args);
    Ok(match callee {
        Value::Fn(f) => apply_fn(callee, f.get(), prefix, tail, env)?,
        Value::NativeFunction(nf) => apply_native(callee, nf.get(), prefix, tail, env)?,
        // Dispatch needs the first argument; the implementation it selects
        // then receives the rest of the seq like any other callee.
        Value::ProtocolFn(_) => match walk(prefix, tail, 1).map_err(value_error_to_eval_error)? {
            Walk::All(args) => flat(args),
            Walk::More(more) => {
                let rest = more.remainder().map_err(value_error_to_eval_error)?;
                Call::Dispatch(callee.clone(), more.items, rest)
            }
        },
        Value::MultiFn(_) => Call::Dispatch(callee.clone(), prefix, tail),
        Value::Keyword(_)
        | Value::Map(_)
        | Value::Set(_)
        | Value::TransientMap(_)
        | Value::TransientSet(_)
        | Value::Vector(_)
        | Value::TransientVector(_) => {
            match walk(prefix, tail, LOOKUP_MAX_ARGS + 1).map_err(value_error_to_eval_error)? {
                Walk::All(args) if args.len() <= LOOKUP_MAX_ARGS => flat(args),
                Walk::All(args) => return Err(too_many(callee, args.len())),
                Walk::More(more) => return Err(too_many(callee, more.items.len())),
            }
        }
        // Not callable: `apply_value` says so without the arguments.
        _ => flat(Vec::new()),
    })
}

fn too_many(callee: &Value, got: usize) -> EvalError {
    EvalError::Arity {
        name: callee.type_name().to_string(),
        expected: format!("1 to {LOOKUP_MAX_ARGS}"),
        got,
    }
}

// ── Bounded walk ────────────────────────────────────────────────────────────

/// The result of taking arguments up to a limit.
enum Walk {
    /// The seq ended: these are all the arguments.
    All(Vec<Value>),
    /// At least `limit` arguments exist; the seq may continue.
    More(Remaining),
}

struct Remaining {
    /// The arguments taken so far, at least `limit` of them.
    items: Vec<Value>,
    /// How many of `items` were prefix arguments.
    prefix_len: usize,
    /// The non-empty seq starting at each element taken from the tail.
    positions: Vec<Value>,
    /// The tail as a seq, not yet realized past what `positions` needed.
    tail: Value,
}

impl Remaining {
    /// The seq of all arguments from index `from`, which must be below
    /// `items.len()`. It shares the tail; only prefix arguments get new cells.
    fn rest_from(&self, from: usize) -> Value {
        if from >= self.prefix_len {
            return self.positions[from - self.prefix_len].clone();
        }
        cons_onto(&self.items[from..self.prefix_len], self.tail.clone())
    }

    /// The arguments after `items`, realizing nothing (so possibly empty).
    fn remainder(&self) -> ValueResult<Value> {
        match self.positions.last() {
            // `builtin_rest` of a realized cell hands back its tail unforced.
            Some(last) => builtin_rest(std::slice::from_ref(last)),
            None => Ok(self.tail.clone()),
        }
    }
}

/// `heads`, in order, consed onto the seq `tail`.
fn cons_onto(heads: &[Value], tail: Value) -> Value {
    heads.iter().rev().fold(tail, |tail, head| {
        Value::Cons(GcPtr::new(CljxCons {
            head: head.clone(),
            tail,
        }))
    })
}

/// `tail` in a form that can be the tail of a cons cell, realizing nothing.
fn unrealized_seq(tail: Value) -> ValueResult<Value> {
    match tail {
        Value::LazySeq(_) | Value::Cons(_) | Value::ChunkedCons(_) | Value::Nil => Ok(tail),
        Value::WithMeta(inner, _) => unrealized_seq(inner.as_ref().clone()),
        other => builtin_seq(&[other]),
    }
}

/// Take arguments until there are at least `limit` of them or the seq ends,
/// realizing no element beyond the `limit`th argument.
fn walk(prefix: Vec<Value>, tail: Value, limit: usize) -> ValueResult<Walk> {
    let prefix_len = prefix.len();
    let _prefix_root = root_values(&prefix);
    let tail = unrealized_seq(tail)?;
    let _tail_root = root_value(&tail);
    let mut items = prefix.clone();
    let mut positions: Vec<Value> = Vec::new();
    let mut cursor = tail.clone();
    while items.len() < limit {
        // Root what is held in Rust while realization runs Clojure code.  The
        // guards are dropped before the vectors grow and may move.
        let seq = {
            let _items_root = root_values(&items);
            let _positions_root = root_values(&positions);
            let _cursor_root = root_value(&cursor);
            builtin_seq(std::slice::from_ref(&cursor))?
        };
        if matches!(seq, Value::Nil) {
            return Ok(Walk::All(items));
        }
        let head = builtin_first(std::slice::from_ref(&seq))?;
        cursor = builtin_rest(std::slice::from_ref(&seq))?;
        items.push(head);
        positions.push(seq);
    }
    Ok(Walk::More(Remaining {
        items,
        prefix_len,
        positions,
        tail,
    }))
}

/// All the arguments: `prefix` followed by the whole of `tail`.
fn collect(mut prefix: Vec<Value>, tail: &Value) -> ValueResult<Vec<Value>> {
    let _prefix_root = root_values(&prefix);
    // The chain under `tail` also holds the elements collected so far.
    let _tail_root = root_value(tail);
    let spread = value_to_seq(tail.unwrap_meta())?;
    drop(_prefix_root);
    prefix.extend(spread);
    Ok(prefix)
}

/// The length of a counted collection.
fn counted_len(tail: &Value) -> Option<usize> {
    match tail {
        Value::Vector(v) => Some(v.get().count()),
        Value::List(l) => Some(l.get().count()),
        Value::Map(m) => Some(m.count()),
        Value::Set(s) => Some(s.count()),
        _ => None,
    }
}

// ── Clojure functions ───────────────────────────────────────────────────────

/// Pick between a flat and a packed call for a function with fixed arities up
/// to `max_fixed` and, optionally, a variadic arity requiring `variadic`.
enum Plan {
    /// Call with exactly these arguments.
    Flat(Vec<Value>),
    /// Call the variadic arity with `(fixed…, rest)`.
    Packed(Vec<Value>),
    /// More arguments than any arity takes.
    TooMany(usize),
}

fn plan(
    prefix: Vec<Value>,
    tail: Value,
    max_fixed: Option<usize>,
    variadic: Option<usize>,
) -> ValueResult<Plan> {
    let limit = max_fixed.max(variadic).map_or(1, |n| n + 1);
    // The exact argument count, when the tail can tell without being walked.
    let counted = counted_len(&tail).map(|len| prefix.len() + len);
    Ok(match walk(prefix, tail, limit)? {
        Walk::All(args) => Plan::Flat(args),
        Walk::More(more) => match variadic {
            Some(required) => {
                let rest = more.rest_from(required);
                let mut args = Vec::with_capacity(required + 1);
                args.extend_from_slice(&more.items[..required]);
                args.push(rest);
                Plan::Packed(args)
            }
            None => Plan::TooMany(counted.unwrap_or(more.items.len())),
        },
    })
}

fn apply_fn(
    callee: &Value,
    f: &CljxFn,
    prefix: Vec<Value>,
    tail: Value,
    env: &mut Env,
) -> Result<Call, EvalError> {
    let variadic = f
        .arities
        .iter()
        .find(|a| a.rest_param.is_some())
        .map(|a| a.params.len());
    let max_fixed = f
        .arities
        .iter()
        .filter(|a| a.rest_param.is_none())
        .map(|a| a.params.len())
        .max();
    // The async call boundary takes flat arguments.
    if variadic.is_some() && f.is_async && env.globals.async_runtime().is_some() {
        let args = collect(prefix, &tail).map_err(value_error_to_eval_error)?;
        return Ok(Call::Flat(callee.clone(), args));
    }
    match plan(prefix, tail, max_fixed, variadic).map_err(value_error_to_eval_error)? {
        Plan::Flat(args) => Ok(Call::Flat(callee.clone(), args)),
        Plan::Packed(args) => Ok(Call::Packed(callee.clone(), args)),
        Plan::TooMany(got) => match select_arity(f, got) {
            Err(error) => Err(error),
            Ok(_) => Err(EvalError::Runtime("apply: no matching arity".into())),
        },
    }
}

// ── Native functions ────────────────────────────────────────────────────────

fn apply_native(
    callee: &Value,
    nf: &NativeFn,
    prefix: Vec<Value>,
    tail: Value,
    env: &mut Env,
) -> Result<Call, EvalError> {
    let flat = |args| Call::Flat(callee.clone(), args);
    // A compiled Clojure function wrapped as a native.
    if let Some(shape) = &nf.shape {
        let required = shape.variadic.as_ref().map(|(required, _)| *required);
        let plan =
            plan(prefix, tail, shape.max_fixed, required).map_err(value_error_to_eval_error)?;
        return match plan {
            Plan::Flat(args) => Ok(flat(args)),
            Plan::Packed(args) => Ok(Call::Packed(callee.clone(), args)),
            Plan::TooMany(got) => Err(EvalError::Arity {
                name: nf.name.to_string(),
                expected: shape
                    .max_fixed
                    .map_or_else(|| "0".to_string(), |n| format!("at most {n}")),
                got,
            }),
        };
    }
    // Core natives that need not see the whole seq.
    if is_lazy(&tail) && is_core(callee, &nf.name, env) {
        match nf.name.as_ref() {
            "concat" => {
                crate::env::policy::check_native(&nf.name)?;
                return lazy_concat(prefix, tail)
                    .map(Call::Done)
                    .map_err(value_error_to_eval_error);
            }
            "=" | "==" | "<" | ">" | "<=" | ">=" => {
                return chained_comparison(callee, prefix, tail, env).map(Call::Done);
            }
            _ => {}
        }
    }
    Ok(match nf.arity {
        // `apply` itself, `swap!` and the other natives that are dispatched by
        // name in `apply_value` are all variadic and take the whole seq.
        Arity::Variadic { .. } => flat(collect(prefix, &tail).map_err(value_error_to_eval_error)?),
        Arity::Fixed(n) => match walk(prefix, tail, n + 1).map_err(value_error_to_eval_error)? {
            Walk::All(args) => flat(args),
            // Too many: `apply_value`'s arity check reports it.
            Walk::More(more) => flat(more.items),
        },
    })
}

fn is_lazy(value: &Value) -> bool {
    matches!(
        value.unwrap_meta(),
        Value::LazySeq(_) | Value::Cons(_) | Value::ChunkedCons(_)
    )
}

/// Is `callee` the function `clojure.core/name` itself?
fn is_core(callee: &Value, name: &str, env: &Env) -> bool {
    let Value::NativeFunction(nf) = callee else {
        return false;
    };
    matches!(
        env.globals.lookup_in_ns("clojure.core", name),
        Some(Value::NativeFunction(core)) if std::ptr::eq(core.get(), nf.get())
    )
}

/// `=` and the ordering comparisons hold for all the arguments when they hold
/// for each adjacent pair, and stop at the first pair for which they do not,
/// as on the JVM.
fn chained_comparison(
    callee: &Value,
    prefix: Vec<Value>,
    tail: Value,
    env: &mut Env,
) -> EvalResult {
    let _prefix_root = root_values(&prefix);
    let mut cursor = cons_onto(
        &prefix,
        unrealized_seq(tail).map_err(value_error_to_eval_error)?,
    );
    let mut previous: Option<Value> = None;
    loop {
        let _cursor_root = root_value(&cursor);
        let _previous_root = previous.as_ref().map(root_value);
        let seq = builtin_seq(std::slice::from_ref(&cursor)).map_err(value_error_to_eval_error)?;
        if matches!(seq, Value::Nil) {
            return Ok(Value::Bool(true));
        }
        let _seq_root = root_value(&seq);
        let next = builtin_first(std::slice::from_ref(&seq)).map_err(value_error_to_eval_error)?;
        let rest = builtin_rest(std::slice::from_ref(&seq)).map_err(value_error_to_eval_error)?;
        if let Some(previous) = &previous {
            let held = apply_value(callee, vec![previous.clone(), next.clone()], env)?;
            if held == Value::Bool(false) {
                return Ok(held);
            }
        }
        drop(_cursor_root);
        drop(_previous_root);
        cursor = rest;
        previous = Some(next);
    }
}

/// `(apply concat prefix… tail)` without collecting the collections.
fn lazy_concat(prefix: Vec<Value>, tail: Value) -> ValueResult<Value> {
    let _prefix_root = root_values(&prefix);
    let _tail_root = root_value(&tail);
    // As on the JVM, choosing among `concat`'s arities looks at up to three
    // arguments when `apply` is called.
    let colls = match walk(prefix.clone(), tail.clone(), 3)? {
        Walk::All(items) => cons_onto(&items, Value::Nil),
        Walk::More(more) => cons_onto(&more.items, more.remainder()?),
    };
    Ok(concat_of(Value::Nil, colls))
}

fn concat_of(current: Value, colls: Value) -> Value {
    Value::LazySeq(GcPtr::new_isolated(LazySeq::new(Box::new(
        ConcatSeqThunk { current, colls },
    ))))
}

/// The concatenation of `current` and every collection in the seq `colls`.
#[derive(Debug)]
struct ConcatSeqThunk {
    current: Value,
    colls: Value,
}

impl cljrs_gc::Trace for ConcatSeqThunk {
    fn trace(&self, visitor: &mut cljrs_gc::MarkVisitor) {
        self.current.trace(visitor);
        self.colls.trace(visitor);
    }
}

impl Thunk for ConcatSeqThunk {
    fn force(&self) -> ValueResult<Value> {
        let mut current = self.current.clone();
        let mut colls = self.colls.clone();
        // Iterate, so a long run of empty collections does not recurse.
        loop {
            let _current_root = root_value(&current);
            let _colls_root = root_value(&colls);
            let seq = builtin_seq(std::slice::from_ref(&current))?;
            if !matches!(seq, Value::Nil) {
                let _seq_root = root_value(&seq);
                let head = builtin_first(std::slice::from_ref(&seq))?;
                let rest = builtin_rest(std::slice::from_ref(&seq))?;
                return Ok(Value::Cons(GcPtr::new(CljxCons {
                    head,
                    tail: concat_of(rest, colls.clone()),
                })));
            }
            let next = builtin_seq(std::slice::from_ref(&colls))?;
            if matches!(next, Value::Nil) {
                return Ok(Value::Nil);
            }
            let _next_root = root_value(&next);
            let head = builtin_first(std::slice::from_ref(&next))?;
            let rest = builtin_rest(std::slice::from_ref(&next))?;
            drop(_current_root);
            drop(_colls_root);
            current = head;
            colls = rest;
        }
    }
}
