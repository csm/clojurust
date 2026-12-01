//! ANF lowering: `Form` AST → `IrFunction`.
//!
//! Receives fully macro-expanded `Form` nodes and produces a well-formed
//! SSA IR in A-normal form.

use std::collections::HashSet;
use std::sync::Arc;

use cljrs_reader::form::{Form, FormKind};

use crate::{BlockId, ClosureTemplate, Const, Inst, IrFunction, KnownFn, Terminator, VarId};

use super::context::{LowerCtx, fresh_global_name_id};
use super::known::{CoreShadows, resolve_known_core_fn};

// ── Free-variable approximation for closure captures ─────────────────────────

/// Collect every symbol name that appears anywhere in `forms`, recursing into
/// all nested forms — including quoted forms and nested `fn` bodies, whose free
/// variables a closure must capture transitively.
///
/// This is a deliberate *over*-approximation of a closure's free variables.
/// Lowering only ever uses it to *remove* locals that provably cannot be
/// referenced (their name never appears) from a closure's capture list:
/// capturing a local whose name merely appears textually is wasteful but safe,
/// whereas missing a genuine reference would leave the variable unbound at
/// runtime.  Relies on the module invariant that bodies are fully
/// macro-expanded, so every real reference is an explicit symbol.
fn collect_symbol_names<'a>(forms: &'a [Form], out: &mut HashSet<&'a str>) {
    for form in forms {
        collect_symbol_names_form(form, out);
    }
}

fn collect_symbol_names_form<'a>(form: &'a Form, out: &mut HashSet<&'a str>) {
    match &form.kind {
        FormKind::Symbol(s) => {
            out.insert(s.as_str());
        }
        FormKind::List(v)
        | FormKind::Vector(v)
        | FormKind::Map(v)
        | FormKind::Set(v)
        | FormKind::AnonFn(v) => collect_symbol_names(v, out),
        FormKind::Quote(b)
        | FormKind::SyntaxQuote(b)
        | FormKind::Unquote(b)
        | FormKind::UnquoteSplice(b)
        | FormKind::Deref(b)
        | FormKind::Var(b)
        | FormKind::TaggedLiteral(_, b) => collect_symbol_names_form(b, out),
        FormKind::Meta(m, f) => {
            collect_symbol_names_form(m, out);
            collect_symbol_names_form(f, out);
        }
        FormKind::ReaderCond { clauses, .. } => collect_symbol_names(clauses, out),
        // Atoms (Nil, Bool, Int, …, Keyword, …) contain no symbol references.
        _ => {}
    }
}

// ── Namespace-level `def` collection ─────────────────────────────────────────

/// Heads that bind their first argument as a var in the current namespace.
///
/// `def` and `defn` are the ones that reach a successful lowering: the rest
/// are interpreter-only (`lower_list` rejects them, and AOT evaluates them
/// instead of compiling them), so a unit containing one falls back to the
/// tree-walker before shadowing can matter.  They are listed anyway because
/// each does bind the name — if one ever becomes lowerable, its shadow is
/// already accounted for rather than silently inlining core's semantics.
/// `declare` binds every argument, so it is handled separately below.
const DEF_HEADS: &[&str] = &[
    "def",
    "defn",
    "defn-",
    "defonce",
    "defmulti",
    "defprotocol",
    "defrecord",
    "deftype",
];

/// Collect the names the forms being lowered bind in the lowering namespace.
///
/// Such a name is bound to *this* namespace's var, so an unqualified call to
/// it is not `clojure.core`'s even when it reuses a core name — the same
/// shadowing an already-interned var causes, except that the unit's own `def`s
/// may not have run yet: AOT compiles a whole file without evaluating its
/// `def`s, so the environment cannot report them (issue #337).
///
/// Collected up front, so a call site above the `def` is lowered the same way
/// as one below it.  Both become dynamic calls that resolve per call, which is
/// what the tree-walking interpreter does.
///
/// Only the name a form binds directly is collected: a `defprotocol`'s method
/// names are not walked out of its body.  Over-collecting costs an inline;
/// under-collecting would inline core's semantics over another binding, so the
/// walk stays on the conservative side wherever the two differ.
fn collect_defined_names(forms: &[Form], out: &mut HashSet<Arc<str>>) {
    for form in forms {
        collect_defined_names_form(form, out);
    }
}

fn collect_defined_names_form(form: &Form, out: &mut HashSet<Arc<str>>) {
    match &form.kind {
        FormKind::List(parts) => {
            let head = match parts.first().map(|f| &f.kind) {
                Some(FormKind::Symbol(head)) => Some(head.as_str()),
                _ => None,
            };
            match head {
                // `(quote (def inc 1))` is data, exactly like `'(def inc 1)`
                // (which arrives as `FormKind::Quote` and is skipped below).
                Some("quote") => return,
                // `(declare a b c)` binds every argument.
                Some("declare") => {
                    for name in parts[1..].iter().filter_map(def_name) {
                        out.insert(Arc::from(name));
                    }
                }
                Some(h) if DEF_HEADS.contains(&h) => {
                    if let Some(name) = parts.get(1).and_then(def_name) {
                        out.insert(Arc::from(name));
                    }
                }
                _ => {}
            }
            collect_defined_names(parts, out);
        }
        FormKind::Vector(v) | FormKind::Map(v) | FormKind::Set(v) | FormKind::AnonFn(v) => {
            collect_defined_names(v, out)
        }
        FormKind::Meta(_, f) | FormKind::Deref(f) | FormKind::TaggedLiteral(_, f) => {
            collect_defined_names_form(f, out)
        }
        FormKind::ReaderCond { clauses, .. } => collect_defined_names(clauses, out),
        // A quoted `(def x ...)` is data, not a definition; every other form
        // kind is an atom.
        _ => {}
    }
}

/// The bare name a `def`-like form binds — `(def ^:private x 1)` binds `x` —
/// or `None` when the name position is not a symbol.
fn def_name(form: &Form) -> Option<&str> {
    let FormKind::Symbol(s) = &peel_meta(form).kind else {
        return None;
    };
    // `(def my.ns/x ...)` still binds `x` in `my.ns`.
    Some(split_ns_name(s).1)
}

/// Strip every layer of `^meta` from a form: metadata stacks, so
/// `^:private ^:dynamic x` reads as `Meta(_, Meta(_, Symbol))`.
fn peel_meta(form: &Form) -> &Form {
    let mut inner = form;
    while let FormKind::Meta(_, next) = &inner.kind {
        inner = next;
    }
    inner
}

// ── Error type ───────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum LowerError {
    UnsupportedForm(String),
    MalformedSpecialForm(String),
}

impl std::fmt::Display for LowerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LowerError::UnsupportedForm(s) => write!(f, "unsupported form in ANF lowering: {s}"),
            LowerError::MalformedSpecialForm(s) => {
                write!(f, "malformed special form in ANF lowering: {s}")
            }
        }
    }
}

impl std::error::Error for LowerError {}

type R = Result<VarId, LowerError>;

// ── Async metadata helper ─────────────────────────────────────────────────────

/// The error for an anonymous `^:async` fn inside a lowered body.
///
/// A lowered closure is a plain `NativeFunction` (IR interpreter) or native
/// closure (JIT/AOT); neither can be dispatched through the async runtime, so
/// lowering one would silently make calling it synchronous once the enclosing
/// body was promoted. Refusing keeps that body on the tree-walker, which builds
/// a real async fn — the same answer in every tier.
fn async_closure_unsupported() -> LowerError {
    LowerError::UnsupportedForm(
        "anonymous ^:async fn: a lowered closure cannot be dispatched as async".into(),
    )
}

// ── Public entry point ────────────────────────────────────────────────────────

/// Lower a function arity's body to an `IrFunction`.
///
/// `name`     — function name (for diagnostics), or `None` for anonymous.
/// `ns`       — current Clojure namespace name.
/// `params`   — flat parameter name list, including the rest param if variadic
///              (the rest param is the last element).  When a parameter is a
///              destructuring pattern, the interpreter has already replaced it
///              with a gensym placeholder name here and recorded the original
///              pattern in `destructures` (see below).
/// `body`     — sequence of already macro-expanded body forms (implicit `do`).
/// `is_async` — whether the function was declared `^:async`.
pub fn lower_fn_body(
    name: Option<&str>,
    ns: &str,
    params: &[Arc<str>],
    body: &[Form],
    is_async: bool,
) -> Result<IrFunction, LowerError> {
    lower_fn_body_destructured(name, ns, params, &[], body, is_async)
}

/// Lower a function arity's body, told what the lowering namespace binds.
///
/// The shorter entry points above lower with no namespace information, which
/// makes every `clojure.core` name resolve to core.  Callers that hold an
/// environment should build a real [`CoreShadows`] instead
/// (`cljrs_runtime::tiered::lower::core_shadows_for`), so a namespace that
/// `def`s, `:refer`s, or `:refer-clojure :exclude`s a core name does not get
/// core's semantics inlined at its call sites.
pub fn lower_fn_body_shadowed(
    name: Option<&str>,
    ns: &str,
    params: &[Arc<str>],
    destructures: &[(usize, Form)],
    body: &[Form],
    is_async: bool,
    shadows: &CoreShadows,
) -> Result<IrFunction, LowerError> {
    lower_fn_body_impl(
        name,
        ns,
        params,
        destructures,
        None,
        body,
        is_async,
        shadows,
    )
}

/// Lower a body whose variadic rest slot requires keyword-argument map
/// normalization before its destructuring prologue.
#[allow(clippy::too_many_arguments)]
pub fn lower_fn_body_shadowed_kwargs(
    name: Option<&str>,
    ns: &str,
    params: &[Arc<str>],
    destructures: &[(usize, Form)],
    kwargs_rest_index: Option<usize>,
    body: &[Form],
    is_async: bool,
    shadows: &CoreShadows,
) -> Result<IrFunction, LowerError> {
    lower_fn_body_impl(
        name,
        ns,
        params,
        destructures,
        kwargs_rest_index,
        body,
        is_async,
        shadows,
    )
}

/// Like [`lower_fn_body`], but expands destructuring patterns on the parameters
/// into explicit bindings at the top of the body.
///
/// `destructures` pairs a parameter index (into `params`) with the original
/// destructuring pattern form.  The interpreter splits a destructured parameter
/// such as `[a b]` into a gensym placeholder name (stored in `params`) plus the
/// pattern (passed here); this prologue binds the gensym to the incoming
/// argument and then expands the pattern against it, exactly as
/// `lower_fn_arity` does for inner `fn*` forms.  The result is that the body's
/// references to the destructured names (`a`, `b`, …) resolve to real IR locals
/// instead of being emitted as `LoadGlobal` for non-existent vars.
pub fn lower_fn_body_destructured(
    name: Option<&str>,
    ns: &str,
    params: &[Arc<str>],
    destructures: &[(usize, Form)],
    body: &[Form],
    is_async: bool,
) -> Result<IrFunction, LowerError> {
    lower_fn_body_impl(
        name,
        ns,
        params,
        destructures,
        None,
        body,
        is_async,
        &CoreShadows::none(),
    )
}

#[allow(clippy::too_many_arguments)]
fn lower_fn_body_impl(
    name: Option<&str>,
    ns: &str,
    params: &[Arc<str>],
    destructures: &[(usize, Form)],
    kwargs_rest_index: Option<usize>,
    body: &[Form],
    is_async: bool,
    shadows: &CoreShadows,
) -> Result<IrFunction, LowerError> {
    // `clojure.core`'s own `def`s *are* the core names, so only other
    // namespaces' definitions shadow.
    let base_ns = versioned_ns_base(ns).unwrap_or(ns);
    let shadows = if base_ns == "clojure.core" {
        shadows.clone()
    } else {
        let mut defined: HashSet<Arc<str>> = HashSet::new();
        collect_defined_names(body, &mut defined);
        shadows.union(defined)
    };

    let mut ctx = LowerCtx::new(name.map(Arc::from), Arc::from(ns)).with_core_shadows(shadows);
    ctx.is_async = is_async;

    // Bind each param to a fresh VarId.
    let mut bound_params: Vec<(Arc<str>, VarId)> = Vec::with_capacity(params.len());
    for pname in params {
        let id = ctx.fresh_var();
        ctx.bind_local(pname.clone(), id);
        bound_params.push((pname.clone(), id));
    }

    // Expand any destructuring patterns into explicit bindings in the prologue,
    // before the body is lowered, so the body sees the pattern's names.
    for (idx, pattern) in destructures {
        let mut var = bound_params[*idx].1;
        if kwargs_rest_index == Some(*idx) {
            let normalized = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(normalized, KnownFn::KwargsMap, vec![var]));
            var = normalized;
        }
        lower_destructure_binding(&mut ctx, pattern, var)?;
    }

    // Lower the body; emit a Return terminator.
    let result = lower_body(&mut ctx, body)?;
    ctx.finish_block(Terminator::Return(result));

    Ok(ctx.build(bound_params))
}

// ── Body lowering ─────────────────────────────────────────────────────────────

fn lower_body(ctx: &mut LowerCtx, forms: &[Form]) -> R {
    if forms.is_empty() {
        return Ok(ctx.emit_const(Const::Nil));
    }
    let mut last = VarId(0);
    for form in forms {
        last = lower_form(ctx, form)?;
    }
    Ok(last)
}

// ── Form dispatch ─────────────────────────────────────────────────────────────

/// Qualify an auto-resolved `::name` against the namespace being lowered.
///
/// An `alias/name` spelling needs the alias table, which this crate has no
/// access to; the caller resolves those with `resolve_auto_forms` before
/// lowering, so one arriving here is a bug rather than something to guess at.
fn auto_qualified(ctx: &LowerCtx, name: &str, what: &str) -> Result<String, LowerError> {
    if name.contains('/') {
        return Err(LowerError::UnsupportedForm(format!(
            "unresolved auto-{what} '{name}': a namespace alias must be resolved before lowering"
        )));
    }
    Ok(format!("{}/{name}", ctx.ns()))
}

fn lower_form(ctx: &mut LowerCtx, form: &Form) -> R {
    ctx.maybe_emit_source_loc(&form.span);
    match &form.kind {
        FormKind::Nil => Ok(ctx.emit_const(Const::Nil)),
        FormKind::Bool(b) => Ok(ctx.emit_const(Const::Bool(*b))),
        FormKind::Int(n) => Ok(ctx.emit_const(Const::Long(*n))),
        FormKind::BigInt(s) => {
            // No bignum Const exists yet: represent as i64 when it fits, but
            // surface an error rather than silently truncating an out-of-range
            // literal to 0 (which would corrupt results).
            match s.parse::<i64>() {
                Ok(n) => Ok(ctx.emit_const(Const::Long(n))),
                Err(_) => Err(LowerError::UnsupportedForm(format!(
                    "integer literal out of i64 range (bignums are not yet supported): {s}"
                ))),
            }
        }
        FormKind::Float(f) => Ok(ctx.emit_const(Const::Double(*f))),
        FormKind::BigDecimal(s) => Ok(ctx.emit_const(Const::BigDecimal(Arc::from(s.as_str())))),
        FormKind::Ratio(s) => Ok(ctx.emit_const(Const::Ratio(Arc::from(s.as_str())))),
        FormKind::Char(c) => Ok(ctx.emit_const(Const::Char(*c))),
        FormKind::Str(s) => Ok(ctx.emit_const(Const::Str(Arc::from(s.as_str())))),
        FormKind::Regex(s) => Ok(ctx.emit_const(Const::Regex(Arc::from(s.as_str())))),
        FormKind::Symbolic(f) => Ok(ctx.emit_const(Const::Double(*f))),
        FormKind::Keyword(s) => Ok(ctx.emit_const(Const::Keyword(Arc::from(s.as_str())))),
        FormKind::AutoKeyword(s) => {
            let full = auto_qualified(ctx, s, "keyword")?;
            Ok(ctx.emit_const(Const::Keyword(Arc::from(full.as_str()))))
        }
        FormKind::AutoSymbol(s) => {
            let full = auto_qualified(ctx, s, "symbol")?;
            lower_symbol(ctx, &full)
        }
        FormKind::Symbol(s) => lower_symbol(ctx, s),
        FormKind::Vector(elems) => {
            let vars: Result<Vec<VarId>, _> = elems.iter().map(|e| lower_form(ctx, e)).collect();
            let vars = vars?;
            let dst = ctx.fresh_var();
            ctx.emit(Inst::AllocVector(dst, vars));
            Ok(dst)
        }
        FormKind::Map(pairs) => {
            // Flat key/value pairs.
            let mut kv_pairs: Vec<(VarId, VarId)> = Vec::with_capacity(pairs.len() / 2);
            let mut i = 0;
            while i + 1 < pairs.len() {
                let k = lower_form(ctx, &pairs[i])?;
                let v = lower_form(ctx, &pairs[i + 1])?;
                kv_pairs.push((k, v));
                i += 2;
            }
            let dst = ctx.fresh_var();
            ctx.emit(Inst::AllocMap(dst, kv_pairs));
            Ok(dst)
        }
        FormKind::Set(elems) => {
            let vars: Result<Vec<VarId>, _> = elems.iter().map(|e| lower_form(ctx, e)).collect();
            let vars = vars?;
            let dst = ctx.fresh_var();
            ctx.emit(Inst::AllocSet(dst, vars));
            Ok(dst)
        }
        FormKind::List(parts) => {
            if parts.is_empty() {
                let dst = ctx.fresh_var();
                ctx.emit(Inst::AllocList(dst, vec![]));
                return Ok(dst);
            }
            lower_list(ctx, parts)
        }
        FormKind::Quote(inner) => lower_quote(ctx, inner),
        FormKind::Deref(inner) => {
            let src = lower_form(ctx, inner)?;
            let dst = ctx.fresh_var();
            ctx.emit(Inst::Deref(dst, src));
            Ok(dst)
        }
        FormKind::Var(inner) => {
            // `#'symbol` — load the Var object.
            if let FormKind::Symbol(s) = &inner.kind {
                let (var_ns, var_name) = split_sym(s, ctx.ns());
                let dst = ctx.fresh_var();
                ctx.emit(Inst::LoadVar(dst, var_ns, var_name));
                Ok(dst)
            } else {
                Err(LowerError::UnsupportedForm(format!(
                    "#' expects symbol, got {:?}",
                    inner.kind
                )))
            }
        }
        FormKind::Meta(meta, inner) => {
            if form.is_async_fn_form() {
                Err(async_closure_unsupported())
            } else if inner.takes_runtime_meta() {
                // The annotation becomes runtime metadata, exactly as the
                // tree-walker's `FormKind::Meta` arm does it. Without this the
                // same expression would answer `meta` one way interpreted and
                // another way once promoted or AOT-compiled.
                lower_meta_attach(ctx, meta, inner)
            } else {
                // A hint, not metadata: the annotation is not even evaluated.
                lower_form(ctx, inner)
            }
        }
        // These should have been expanded before reaching the lowering pass.
        FormKind::SyntaxQuote(_)
        | FormKind::Unquote(_)
        | FormKind::UnquoteSplice(_)
        | FormKind::AnonFn(_) => Err(LowerError::UnsupportedForm(format!(
            "un-expanded reader macro: {:?}",
            form.kind
        ))),
        FormKind::ReaderCond { .. } => Err(LowerError::UnsupportedForm(
            "un-expanded reader conditional".to_string(),
        )),
        FormKind::TaggedLiteral(tag, _) => Err(LowerError::UnsupportedForm(format!(
            "tagged literal #{tag} not supported in IR lowering"
        ))),
    }
}

// ── Reader metadata ───────────────────────────────────────────────────────────

/// Emit a call to a `clojure.core` function by name.
///
/// Metadata attachment is rare enough that a dynamic call costs nothing worth
/// a dedicated instruction, and going through the ordinary call path means
/// every backend — IR interpreter, JIT and AOT codegen — supports it already.
fn call_core(ctx: &mut LowerCtx, name: &'static str, args: Vec<VarId>) -> R {
    let callee = ctx.fresh_var();
    ctx.emit(Inst::LoadGlobal(
        callee,
        Arc::from("clojure.core"),
        Arc::from(name),
    ));
    let dst = ctx.fresh_var();
    ctx.emit(Inst::Call(dst, callee, args));
    Ok(dst)
}

/// Lower a `^meta` annotation to the map it denotes, expanding the same reader
/// shorthands the tree-walker's `expand_meta_annotation` does.
fn lower_meta_annotation(ctx: &mut LowerCtx, meta: &Form) -> R {
    fn entry(ctx: &mut LowerCtx, k: VarId, v: VarId) -> VarId {
        let dst = ctx.fresh_var();
        ctx.emit(Inst::AllocMap(dst, vec![(k, v)]));
        dst
    }
    match &meta.kind {
        // `^:kw` → `{:kw true}`; an auto-keyword resolves against the reading
        // namespace, which `lower_form` already knows how to do.
        FormKind::Keyword(_) | FormKind::AutoKeyword(_) => {
            let k = lower_form(ctx, meta)?;
            let t = ctx.emit_const(Const::Bool(true));
            Ok(entry(ctx, k, t))
        }
        // `^Sym` → `{:tag Sym}`: the tag is the symbol itself, never the value
        // the symbol resolves to — so this must not go through `lower_symbol`.
        FormKind::Symbol(s) => {
            let k = ctx.emit_const(Const::Keyword(Arc::from("tag")));
            let v = ctx.emit_const(Const::Symbol(Arc::from(s.as_str())));
            Ok(entry(ctx, k, v))
        }
        // `^"Str"` → `{:tag "Str"}`
        FormKind::Str(s) => {
            let k = ctx.emit_const(Const::Keyword(Arc::from("tag")));
            let v = ctx.emit_const(Const::Str(Arc::from(s.as_str())));
            Ok(entry(ctx, k, v))
        }
        // Already data — the macro expander quoted what it rebuilt from a value.
        FormKind::Quote(inner) => lower_quote(ctx, inner),
        // A map literal: its values are evaluated in place.
        FormKind::Map(_) => lower_form(ctx, meta),
        // Anything else is a malformed annotation. Declining to lower defers to
        // the tree-walker, which rejects it with the canonical message —
        // lowering it instead would report the *merge* failing on a non-map,
        // so the two tiers would disagree on the error.
        _ => Err(LowerError::UnsupportedForm(format!(
            "metadata must be Symbol, Keyword, String or Map, got {:?}",
            meta.kind
        ))),
    }
}

/// Lower a `^meta` annotation appearing *inside* `quote`, where the general
/// case is data rather than something to evaluate.
///
/// The shorthand table is the same one [`lower_meta_annotation`] uses; only the
/// general case differs, exactly as it does between the tree-walker's two
/// callers of `expand_meta_annotation`.
fn lower_quote_annotation(ctx: &mut LowerCtx, meta: &Form) -> R {
    fn entry(ctx: &mut LowerCtx, k: VarId, v: VarId) -> VarId {
        let dst = ctx.fresh_var();
        ctx.emit(Inst::AllocMap(dst, vec![(k, v)]));
        dst
    }
    match &meta.kind {
        FormKind::Keyword(_) | FormKind::AutoKeyword(_) => {
            let k = lower_quote(ctx, meta)?;
            let t = ctx.emit_const(Const::Bool(true));
            Ok(entry(ctx, k, t))
        }
        FormKind::Symbol(s) => {
            let k = ctx.emit_const(Const::Keyword(Arc::from("tag")));
            let v = ctx.emit_const(Const::Symbol(Arc::from(s.as_str())));
            Ok(entry(ctx, k, v))
        }
        FormKind::Str(s) => {
            let k = ctx.emit_const(Const::Keyword(Arc::from("tag")));
            let v = ctx.emit_const(Const::Str(Arc::from(s.as_str())));
            Ok(entry(ctx, k, v))
        }
        FormKind::Map(_) | FormKind::Quote(_) => lower_quote(ctx, meta),
        _ => Err(LowerError::UnsupportedForm(format!(
            "metadata must be Symbol, Keyword, String or Map, got {:?}",
            meta.kind
        ))),
    }
}

/// `^m form`, where `form` constructs an `IObj`: attach the annotation to the
/// value it produces.
///
/// Merging rather than replacing is what makes stacked annotations
/// (`^:a ^:b [1]`) both survive with the outer one winning, matching
/// `builtins::form::attach_meta` in the tree-walker. `(merge nil m)` is `m`,
/// so an unannotated value needs no special case.
fn lower_meta_attach(ctx: &mut LowerCtx, meta: &Form, inner: &Form) -> R {
    let value = lower_form(ctx, inner)?;
    let annotation = lower_meta_annotation(ctx, meta)?;
    let existing = call_core(ctx, "meta", vec![value])?;
    let merged = call_core(ctx, "merge", vec![existing, annotation])?;
    call_core(ctx, "with-meta", vec![value, merged])
}

// ── List dispatch ─────────────────────────────────────────────────────────────

fn lower_list(ctx: &mut LowerCtx, parts: &[Form]) -> R {
    let head = &parts[0];
    let args = &parts[1..];

    // Keyword-as-function: (:key m) → (get m :key)
    if let FormKind::Keyword(s) = &head.kind {
        return match args.len() {
            1 => {
                let m = lower_form(ctx, &args[0])?;
                let k = ctx.emit_const(Const::Keyword(Arc::from(s.as_str())));
                let dst = ctx.fresh_var();
                ctx.emit(Inst::CallKnown(dst, KnownFn::Get, vec![m, k]));
                Ok(dst)
            }
            2 => {
                // (:key m default) — fall through to dynamic call
                let callee = lower_form(ctx, head)?;
                let arg_vars: Result<Vec<VarId>, _> =
                    args.iter().map(|a| lower_form(ctx, a)).collect();
                let arg_vars = arg_vars?;
                let dst = ctx.fresh_var();
                ctx.emit(Inst::Call(dst, callee, arg_vars));
                Ok(dst)
            }
            n => Err(LowerError::MalformedSpecialForm(format!(
                "keyword lookup expects 1 or 2 args, got {n}"
            ))),
        };
    }

    // Non-symbol head (lambda, etc.) — generic call.
    let FormKind::Symbol(sym) = &head.kind else {
        return lower_call(ctx, head, args);
    };

    match sym.as_str() {
        "if" => lower_if(ctx, args),
        "do" => lower_body(ctx, args),
        "let" | "let*" => lower_let(ctx, args),
        "loop" | "loop*" => lower_loop(ctx, args),
        "recur" => lower_recur(ctx, args),
        "def" => lower_def(ctx, args),
        // `(fn ^:async [..] ..)` / `(fn name ^:async [..] ..)` — see
        // `async_closure_unsupported`.
        "fn" | "fn*" if Form::fn_args_request_async(args) => Err(async_closure_unsupported()),
        "fn" | "fn*" => lower_fn(ctx, args, false),
        "defn" => lower_defn(ctx, args),
        "quote" => {
            if args.len() != 1 {
                return Err(LowerError::MalformedSpecialForm(
                    "quote expects 1 argument".into(),
                ));
            }
            lower_quote(ctx, &args[0])
        }
        "await" => lower_await(ctx, args),
        "throw" => lower_throw(ctx, args),
        "set!" => lower_set_bang(ctx, args),
        "and" => lower_and(ctx, args),
        "or" => lower_or(ctx, args),
        "try" => lower_try(ctx, args),
        "binding" => lower_binding(ctx, args),
        "letfn" => lower_letfn(ctx, args),
        "with-out-str" => lower_with_out_str(ctx, args),
        // `(var sym)` — same as the `#'sym` reader form: load the Var object.
        // Without this arm the form would lower to a call of clojure.core's
        // `var` stub (which returns nil), so `((var f) …)` broke with
        // "not callable: <nil>" as soon as the caller was IR-promoted.
        "var" => {
            if let Some(FormKind::Symbol(s)) = args.first().map(|f| &f.kind) {
                let (var_ns, var_name) = split_sym(s, ctx.ns());
                let dst = ctx.fresh_var();
                ctx.emit(Inst::LoadVar(dst, var_ns, var_name));
                Ok(dst)
            } else {
                Err(LowerError::MalformedSpecialForm(
                    "var expects a symbol argument".into(),
                ))
            }
        }
        // Module-level forms should never reach here.
        "ns" | "require" | "in-ns" | "alias" | "load-file" => Err(LowerError::UnsupportedForm(
            format!("{} is a module-level form and cannot be compiled", sym),
        )),
        // These should be expanded before lowering.
        "defmacro" | "defonce" => Err(LowerError::UnsupportedForm(format!(
            "{sym} should be expanded before ANF lowering"
        ))),
        // Interpreter-only special forms the lowerer has no IR equivalent
        // for.  These MUST be rejected (falling back to tree-walking):
        // lowering them as generic calls would resolve their clojure.core
        // stub vars, which return nil — silently corrupting the function
        // once it is IR-promoted.  The datatype/protocol/multimethod family
        // is named once, in `dispatch_family`.
        "defn-" | "." => Err(LowerError::UnsupportedForm(format!(
            "{sym} is interpreter-only and cannot be lowered to IR"
        ))),
        _ if crate::lower::in_dispatch_family(sym) => Err(LowerError::UnsupportedForm(format!(
            "{sym} is interpreter-only and cannot be lowered to IR"
        ))),
        // `(.method target args…)` interop — lower to a name-marked direct
        // call (the leading dot is the marker).  The IR interpreter routes
        // these to the tree-walker's method dispatch; Cranelift/wasm codegen
        // reject the unknown name, so such functions decline JIT compilation
        // instead of miscompiling to a nil call.
        _ if crate::lower::is_method_sugar(sym) => {
            if args.is_empty() {
                return Err(LowerError::MalformedSpecialForm(format!(
                    "{sym} requires a target object"
                )));
            }
            let arg_vars: Result<Vec<VarId>, _> = args.iter().map(|a| lower_form(ctx, a)).collect();
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallDirect(dst, Arc::from(sym.as_str()), arg_vars?));
            Ok(dst)
        }
        // Everything else is a generic function call.
        _ => lower_call(ctx, head, args),
    }
}

// ── Special forms ─────────────────────────────────────────────────────────────

fn lower_if(ctx: &mut LowerCtx, args: &[Form]) -> R {
    if args.is_empty() || args.len() > 3 {
        return Err(LowerError::MalformedSpecialForm(
            "if expects 1-3 arguments".into(),
        ));
    }
    let test = lower_form(ctx, &args[0])?;
    let then_block = ctx.fresh_block();
    let else_block = ctx.fresh_block();
    let join_block = ctx.fresh_block();

    ctx.finish_block(Terminator::Branch {
        cond: test,
        then_block,
        else_block,
    });

    // Then branch.
    ctx.start_block(then_block);
    let then_val = if args.len() >= 2 {
        lower_form(ctx, &args[1])?
    } else {
        ctx.emit_const(Const::Nil)
    };
    let then_exit = ctx.current_block_id();
    ctx.finish_block(Terminator::Jump(join_block));

    // Else branch.
    ctx.start_block(else_block);
    let else_val = if args.len() >= 3 {
        lower_form(ctx, &args[2])?
    } else {
        ctx.emit_const(Const::Nil)
    };
    let else_exit = ctx.current_block_id();
    ctx.finish_block(Terminator::Jump(join_block));

    // Join with phi.
    ctx.start_block(join_block);
    let result = ctx.fresh_var();
    ctx.emit_phi(result, vec![(then_exit, then_val), (else_exit, else_val)]);
    Ok(result)
}

// ── Destructuring ─────────────────────────────────────────────────────────────

fn lower_destructure_binding(
    ctx: &mut LowerCtx,
    pattern: &Form,
    val: VarId,
) -> Result<(), LowerError> {
    match &pattern.kind {
        FormKind::Symbol(s) => {
            ctx.bind_local(Arc::from(s.as_str()), val);
            Ok(())
        }
        FormKind::Vector(pats) => lower_destructure_sequential(ctx, pats, val),
        FormKind::Map(pairs) => lower_destructure_associative(ctx, pairs, val),
        // `^long x` (etc.): a primitive type hint on a `let`/`loop` binding.
        // Record a representation seed for the bound local (folded soundly
        // through `meet` in type inference) and bind the inner pattern.
        FormKind::Meta(meta, inner) => {
            if let FormKind::Symbol(_) = &inner.kind
                && let Some(repr) = meta_tag_repr(meta)
            {
                ctx.local_seed_reprs.push((val, repr));
            }
            lower_destructure_binding(ctx, inner, val)
        }
        _ => Err(LowerError::UnsupportedForm(format!(
            "unsupported binding pattern: {:?}",
            pattern.kind
        ))),
    }
}

/// Resolve a `^meta` tag form to a scalar [`Repr`] seed, or `None` for tags
/// with no unboxed scalar representation (arrays, unknown/non-primitive tags).
/// Handles the `^sym` shorthand and the `^{:tag sym}` map form.
fn meta_tag_repr(meta: &Form) -> Option<crate::Repr> {
    let tag = match &meta.kind {
        FormKind::Symbol(s) => s.as_str(),
        FormKind::Map(entries) => entries.chunks(2).find_map(|kv| {
            let is_tag = matches!(&kv[0].kind, FormKind::Keyword(k) if k == "tag");
            match (is_tag, kv.get(1).map(|f| &f.kind)) {
                (true, Some(FormKind::Symbol(s))) => Some(s.as_str()),
                (true, Some(FormKind::Str(s))) => Some(s.as_str()),
                _ => None,
            }
        })?,
        _ => return None,
    };
    // Strip any namespace (`clojure.core/long` → `long`).
    let tag = tag.rsplit('/').next().unwrap_or(tag);
    match tag {
        "long" | "int" => Some(crate::Repr::Long),
        "double" | "float" => Some(crate::Repr::Double),
        "boolean" => Some(crate::Repr::Bool),
        "longs" => Some(crate::Repr::LongArray),
        "doubles" => Some(crate::Repr::DoubleArray),
        _ => None,
    }
}

fn lower_destructure_sequential(
    ctx: &mut LowerCtx,
    pattern: &[Form],
    val: VarId,
) -> Result<(), LowerError> {
    let n = pattern.len();
    let mut i = 0;
    let mut pos_idx: usize = 0;

    while i < n {
        let p = &pattern[i];
        match &p.kind {
            FormKind::Symbol(s) if s == "&" => {
                // Rest pattern
                i += 1;
                if i >= n {
                    return Err(LowerError::MalformedSpecialForm(
                        "& must be followed by a pattern".into(),
                    ));
                }
                let rest_var = lower_emit_rest_from(ctx, val, pos_idx);
                lower_destructure_binding(ctx, &pattern[i], rest_var)?;
                i += 1;
                // Optional `:as alias` after rest
                if i + 1 < n
                    && let FormKind::Keyword(k) = &pattern[i].kind
                    && k == "as"
                {
                    lower_destructure_binding(ctx, &pattern[i + 1], val)?;
                    // don't advance i — the outer loop will stop
                }
            }
            FormKind::Keyword(k) if k == "as" => {
                i += 1;
                if i < n {
                    lower_destructure_binding(ctx, &pattern[i], val)?;
                }
                i += 1;
            }
            _ => {
                let item = lower_emit_nth(ctx, val, pos_idx as i64);
                lower_destructure_binding(ctx, p, item)?;
                pos_idx += 1;
                i += 1;
            }
        }
    }
    Ok(())
}

fn lower_emit_nth(ctx: &mut LowerCtx, val: VarId, idx: i64) -> VarId {
    let idx_var = ctx.emit_const(Const::Long(idx));
    let dst = ctx.fresh_var();
    // Sequential destructuring binds missing positions to nil — `(nth coll idx
    // nil)` — so it must never throw on a short collection.  Use the lenient
    // nth, not `KnownFn::Nth` (which throws out-of-bounds, matching user-level
    // `(nth v i)`).
    ctx.emit(Inst::CallKnown(
        dst,
        KnownFn::NthLenient,
        vec![val, idx_var],
    ));
    dst
}

fn lower_emit_rest_from(ctx: &mut LowerCtx, val: VarId, idx: usize) -> VarId {
    let mut current = val;
    for _ in 0..idx {
        let dst = ctx.fresh_var();
        ctx.emit(Inst::CallKnown(dst, KnownFn::Rest, vec![current]));
        current = dst;
    }
    // Wrap in `seq` to normalize nil for empty rest.
    let dst = ctx.fresh_var();
    ctx.emit(Inst::CallKnown(dst, KnownFn::Seq, vec![current]));
    dst
}

fn lower_destructure_associative(
    ctx: &mut LowerCtx,
    pairs: &[Form],
    val: VarId,
) -> Result<(), LowerError> {
    // Collect `:or` defaults first (flat map pairs).
    let mut defaults: Vec<(String, Form)> = Vec::new();
    let mut i = 0;
    while i + 1 < pairs.len() {
        if let FormKind::Keyword(k) = &pairs[i].kind
            && k == "or"
            && let FormKind::Map(or_pairs) = &pairs[i + 1].kind
        {
            let mut j = 0;
            while j + 1 < or_pairs.len() {
                if let FormKind::Symbol(sym) = &or_pairs[j].kind {
                    defaults.push((sym.clone(), or_pairs[j + 1].clone()));
                }
                j += 2;
            }
        }
        i += 2;
    }

    // Second pass: process bindings.
    i = 0;
    while i + 1 < pairs.len() {
        let k = &pairs[i];
        let v = &pairs[i + 1];

        // A `:keys`/`:strs`/`:syms` directive keyword may itself be
        // namespace-qualified (`:person/keys [a b]`), supplying a default
        // namespace for every unqualified entry in its vector; an
        // individual entry's own namespace (`ui/dest`) takes precedence.
        let directive = if let FormKind::Keyword(kname) = &k.kind {
            Some(split_ns_name(kname))
        } else {
            None
        };

        match directive {
            Some((directive_ns, "keys")) => {
                if let FormKind::Vector(syms) = &v.kind {
                    for sym_form in syms {
                        if let FormKind::Symbol(sym) | FormKind::Keyword(sym) = &sym_form.kind {
                            let (sym_ns, sym_name) = split_ns_name(sym);
                            let full_key = match sym_ns.or(directive_ns) {
                                Some(ns) => format!("{ns}/{sym_name}"),
                                None => sym_name.to_string(),
                            };
                            let kw_var =
                                ctx.emit_const(Const::Keyword(Arc::from(full_key.as_str())));
                            let got = lower_emit_get(ctx, val, kw_var);
                            let final_var = apply_default_if_nil(ctx, got, sym_name, &defaults)?;
                            ctx.bind_local(Arc::from(sym_name), final_var);
                        }
                    }
                }
            }
            Some((_, "strs")) => {
                if let FormKind::Vector(syms) = &v.kind {
                    for sym_form in syms {
                        if let FormKind::Symbol(sym) = &sym_form.kind {
                            let str_var = ctx.emit_const(Const::Str(Arc::from(sym.as_str())));
                            let got = lower_emit_get(ctx, val, str_var);
                            let final_var = apply_default_if_nil(ctx, got, sym, &defaults)?;
                            ctx.bind_local(Arc::from(sym.as_str()), final_var);
                        }
                    }
                }
            }
            Some((directive_ns, "syms")) => {
                if let FormKind::Vector(syms) = &v.kind {
                    for sym_form in syms {
                        if let FormKind::Symbol(sym) = &sym_form.kind {
                            let (sym_ns, sym_name) = split_ns_name(sym);
                            let full_key = match sym_ns.or(directive_ns) {
                                Some(ns) => format!("{ns}/{sym_name}"),
                                None => sym_name.to_string(),
                            };
                            let sym_var =
                                ctx.emit_const(Const::Symbol(Arc::from(full_key.as_str())));
                            let got = lower_emit_get(ctx, val, sym_var);
                            let final_var = apply_default_if_nil(ctx, got, sym_name, &defaults)?;
                            ctx.bind_local(Arc::from(sym_name), final_var);
                        }
                    }
                }
            }
            Some((_, "as")) => {
                if let FormKind::Symbol(sym) = &v.kind {
                    ctx.bind_local(Arc::from(sym.as_str()), val);
                }
            }
            Some((_, "or")) => {
                // Already collected above; skip.
            }
            _ => {
                // Regular {binding-form lookup-key}
                let key_var = lower_form(ctx, v)?;
                let got = lower_emit_get(ctx, val, key_var);
                // If binding target is a symbol, try to apply default.
                let final_var = if let FormKind::Symbol(sym) = &k.kind {
                    apply_default_if_nil(ctx, got, sym, &defaults)?
                } else {
                    got
                };
                lower_destructure_binding(ctx, k, final_var)?;
            }
        }
        i += 2;
    }
    Ok(())
}

fn lower_emit_get(ctx: &mut LowerCtx, map: VarId, key: VarId) -> VarId {
    let dst = ctx.fresh_var();
    ctx.emit(Inst::CallKnown(dst, KnownFn::Get, vec![map, key]));
    dst
}

fn apply_default_if_nil(
    ctx: &mut LowerCtx,
    got: VarId,
    sym: &str,
    defaults: &[(String, Form)],
) -> R {
    let default_form = defaults.iter().find(|(s, _)| s == sym).map(|(_, f)| f);
    match default_form {
        Some(def) => lower_with_default(ctx, got, def),
        None => Ok(got),
    }
}

fn lower_with_default(ctx: &mut LowerCtx, got: VarId, default_form: &Form) -> R {
    // `destructure` expands an `:or` entry to `(get m :k default)`, and `get`
    // is an ordinary function: its third argument is evaluated whether or not
    // the key is present.  So the default is lowered into the *current* block —
    // straight-line, unconditional — and the nil check only selects between the
    // two already-computed values.  Lowering it into the `then` block instead
    // would make a side-effecting or throwing default fire only on a miss,
    // which is what the tree-walker does not do (see
    // `cljrs-runtime/src/interp/destructure.rs`); with tier-up mid-program that
    // divergence is observable as a behaviour change partway through a run.
    let default_var = lower_form(ctx, default_form)?;

    let nil_check = ctx.fresh_var();
    ctx.emit(Inst::CallKnown(nil_check, KnownFn::IsNil, vec![got]));

    // The select: both arms are empty, so no evaluation is conditional.  The
    // phi picks `default_var` when the looked-up value was nil, `got` otherwise.
    let then_block = ctx.fresh_block();
    let else_block = ctx.fresh_block();
    let merge_block = ctx.fresh_block();

    ctx.finish_block(Terminator::Branch {
        cond: nil_check,
        then_block,
        else_block,
    });

    ctx.start_block(then_block);
    let then_exit = ctx.current_block_id();
    ctx.finish_block(Terminator::Jump(merge_block));

    ctx.start_block(else_block);
    let else_exit = ctx.current_block_id();
    ctx.finish_block(Terminator::Jump(merge_block));

    ctx.start_block(merge_block);
    let result = ctx.fresh_var();
    ctx.emit_phi(result, vec![(then_exit, default_var), (else_exit, got)]);
    Ok(result)
}

// ── let ───────────────────────────────────────────────────────────────────────

fn lower_let(ctx: &mut LowerCtx, args: &[Form]) -> R {
    if args.is_empty() {
        return Err(LowerError::MalformedSpecialForm(
            "let requires a binding vector".into(),
        ));
    }
    let Some(bindings) = args[0].as_vector() else {
        return Err(LowerError::MalformedSpecialForm(
            "let bindings must be a vector".into(),
        ));
    };
    if bindings.len() % 2 != 0 {
        return Err(LowerError::MalformedSpecialForm(
            "let requires even number of binding forms".into(),
        ));
    }

    ctx.push_scope();
    let mut i = 0;
    while i + 1 < bindings.len() {
        let pattern = &bindings[i];
        let val = lower_form(ctx, &bindings[i + 1])?;
        lower_destructure_binding(ctx, pattern, val)?;
        i += 2;
    }
    let result = lower_body(ctx, &args[1..])?;
    ctx.pop_scope();
    Ok(result)
}

// ── loop ──────────────────────────────────────────────────────────────────────

struct BindingInfo {
    pattern: Form,
    gensym_name: Arc<str>,
    init_val: VarId,
}

fn lower_loop(ctx: &mut LowerCtx, args: &[Form]) -> R {
    if args.is_empty() {
        return Err(LowerError::MalformedSpecialForm(
            "loop requires a binding vector".into(),
        ));
    }
    let Some(bindings) = args[0].as_vector() else {
        return Err(LowerError::MalformedSpecialForm(
            "loop bindings must be a vector".into(),
        ));
    };
    if bindings.len() % 2 != 0 {
        return Err(LowerError::MalformedSpecialForm(
            "loop requires even number of binding forms".into(),
        ));
    }

    // Evaluate initial values; generate gensym names for phi nodes.
    // Initial entry binds like `let`: each initializer sees the patterns bound
    // by the initializers before it, so bind them in a temporary scope as we
    // go.  The header block rebinds the patterns from the phi nodes.
    let mut binding_info: Vec<BindingInfo> = Vec::new();
    ctx.push_scope();
    let mut i = 0;
    while i + 1 < bindings.len() {
        let pattern = bindings[i].clone();
        let init_val = match lower_form(ctx, &bindings[i + 1]) {
            Ok(v) => v,
            Err(e) => {
                ctx.pop_scope();
                return Err(e);
            }
        };
        if i + 2 < bindings.len() {
            let bound = if let FormKind::Symbol(s) = &pattern.kind {
                ctx.bind_local(Arc::from(s.as_str()), init_val);
                Ok(())
            } else {
                lower_destructure_binding(ctx, &pattern, init_val)
            };
            if let Err(e) = bound {
                ctx.pop_scope();
                return Err(e);
            }
        }
        let gensym_name: Arc<str> = Arc::from(format!("__loop_{}", ctx.fresh_var().0).as_str());
        binding_info.push(BindingInfo {
            pattern,
            gensym_name,
            init_val,
        });
        i += 2;
    }
    ctx.pop_scope();

    let header = ctx.fresh_block();
    let init_block = ctx.current_block_id();
    ctx.finish_block(Terminator::Jump(header));

    // Header block: phi nodes for each binding.
    ctx.start_block(header);
    ctx.push_scope();

    let phi_vars: Vec<VarId> = binding_info
        .iter()
        .map(|b| {
            let phi_var = ctx.fresh_var();
            ctx.emit_phi(phi_var, vec![(init_block, b.init_val)]);
            ctx.bind_local(b.gensym_name.clone(), phi_var);
            phi_var
        })
        .collect();

    // Apply destructuring from phi vars to the actual patterns.
    for (info, &phi_var) in binding_info.iter().zip(phi_vars.iter()) {
        if let FormKind::Symbol(s) = &info.pattern.kind {
            ctx.bind_local(Arc::from(s.as_str()), phi_var);
        } else {
            lower_destructure_binding(ctx, &info.pattern, phi_var)?;
        }
    }

    ctx.push_loop_header(header, phi_vars);

    let body_result = lower_body(ctx, &args[1..])?;
    let body_exit = ctx.current_block_id();

    ctx.pop_loop_header();

    let exit_block = ctx.fresh_block();
    ctx.finish_block(Terminator::Jump(exit_block));
    ctx.pop_scope();

    ctx.start_block(exit_block);
    let result = ctx.fresh_var();
    ctx.emit_phi(result, vec![(body_exit, body_result)]);
    Ok(result)
}

// ── recur ─────────────────────────────────────────────────────────────────────

fn lower_recur(ctx: &mut LowerCtx, args: &[Form]) -> R {
    let arg_vars: Result<Vec<VarId>, _> = args.iter().map(|a| lower_form(ctx, a)).collect();
    let arg_vars = arg_vars?;

    let (header, phi_vars) = ctx
        .current_loop_header()
        .ok_or_else(|| LowerError::MalformedSpecialForm("recur outside of loop".into()))?;

    let recur_block = ctx.current_block_id();

    // Patch each phi node in the header with our new predecessor.
    for (i, &arg_var) in arg_vars.iter().enumerate() {
        ctx.update_phi_in_header(header, i, recur_block, arg_var);
    }

    ctx.finish_block(Terminator::RecurJump {
        target: header,
        args: arg_vars,
    });
    let _ = phi_vars; // used only for arity check if needed

    // Dead block after recur.
    let new_block = ctx.fresh_block();
    ctx.start_block(new_block);
    Ok(ctx.emit_const(Const::Nil))
}

// ── def ───────────────────────────────────────────────────────────────────────

fn lower_def(ctx: &mut LowerCtx, args: &[Form]) -> R {
    if args.is_empty() {
        return Err(LowerError::MalformedSpecialForm(
            "def requires a name".into(),
        ));
    }
    // Name may carry metadata, possibly stacked: `(def ^:private ^:dynamic x 1)`.
    let Some(name_str) = args[0].as_symbol().map(Arc::<str>::from) else {
        return Err(LowerError::MalformedSpecialForm(
            "def name must be a symbol".into(),
        ));
    };
    let ns = ctx.ns().clone();

    let val = if args.len() >= 2 {
        lower_form(ctx, &args[1])?
    } else {
        ctx.emit_const(Const::Nil)
    };

    let dst = ctx.fresh_var();
    ctx.emit(Inst::DefVar(dst, ns, name_str, val));
    Ok(dst)
}

// ── defn ──────────────────────────────────────────────────────────────────────

fn lower_defn(ctx: &mut LowerCtx, args: &[Form]) -> R {
    if args.is_empty() {
        return Err(LowerError::MalformedSpecialForm(
            "defn requires a name".into(),
        ));
    }
    // Name may carry `^:async` metadata: `(defn ^:async foo [x] ...)`.
    let (name_metas, name_form) = args[0].peel_meta();
    let Some(name_str) = name_form.as_symbol().map(str::to_string) else {
        return Err(LowerError::MalformedSpecialForm(
            "defn name must be a symbol".into(),
        ));
    };
    let is_async = name_metas.iter().any(|m| m.requests_async());

    // Normalise args[0] to a plain symbol (strip metadata for fn name arg).
    let plain_name_form = Form::new(FormKind::Symbol(name_str.clone()), args[0].span.clone());

    // Skip optional docstring.
    let rest_start = if args.len() > 2 {
        if args[1].as_string().is_some() { 2 } else { 1 }
    } else {
        1
    };

    // Build (fn name params body...) args.
    let fn_args: Vec<Form> = std::iter::once(plain_name_form)
        .chain(args[rest_start..].iter().cloned())
        .collect();
    // `(defn name ^:async [..] ..)` — the annotation on the params vector.
    let is_async = is_async || Form::fn_args_request_async(&fn_args);

    let fn_val = lower_fn(ctx, &fn_args, is_async)?;
    let ns = ctx.ns().clone();
    let dst = ctx.fresh_var();
    ctx.emit(Inst::DefVar(dst, ns, Arc::from(name_str.as_str()), fn_val));
    Ok(dst)
}

// ── :pre/:post condition desugaring ──────────────────────────────────────────

/// Mirror of the interpreter's `desugar_pre_post_conditions`.
///
/// If the body begins with a `{:pre [...] :post [...]}` map, rewrite it into
/// explicit `(assert ...)` forms so the IR lowerer generates the same checks as
/// the tree-walking interpreter.  `%` is bound to the return value inside
/// `:post` conditions via `(let* [% <body>] post-asserts... %)`.
fn desugar_pre_post_conditions(body: &[Form]) -> Vec<Form> {
    let first = match body.first() {
        Some(f) => f,
        None => return body.to_vec(),
    };
    let entries = match first.as_map() {
        Some(entries) => entries,
        None => return body.to_vec(),
    };

    let mut pre_conds: Vec<Form> = Vec::new();
    let mut post_conds: Vec<Form> = Vec::new();
    let mut has_conditions = false;

    for chunk in entries.chunks(2) {
        if chunk.len() < 2 {
            break;
        }
        let (key, val) = (&chunk[0], &chunk[1]);
        match &key.kind {
            FormKind::Keyword(k) if k == "pre" => {
                if let FormKind::Vector(conds) = &val.kind {
                    pre_conds.extend_from_slice(conds);
                    has_conditions = true;
                }
            }
            FormKind::Keyword(k) if k == "post" => {
                if let FormKind::Vector(conds) = &val.kind {
                    post_conds.extend_from_slice(conds);
                    has_conditions = true;
                }
            }
            _ => {}
        }
    }

    if !has_conditions {
        return body.to_vec();
    }

    let real_body = &body[1..];
    let span = first.span.clone();
    let mut new_body: Vec<Form> = Vec::new();

    for cond in &pre_conds {
        new_body.push(make_assert_call(cond, &span));
    }

    if post_conds.is_empty() {
        new_body.extend_from_slice(real_body);
    } else {
        let percent = Form::new(FormKind::Symbol("%".to_string()), span.clone());
        let body_expr = if real_body.len() == 1 {
            real_body[0].clone()
        } else {
            let mut do_forms = vec![Form::new(FormKind::Symbol("do".to_string()), span.clone())];
            do_forms.extend_from_slice(real_body);
            Form::new(FormKind::List(do_forms), span.clone())
        };
        let binding_vec = Form::new(
            FormKind::Vector(vec![percent.clone(), body_expr]),
            span.clone(),
        );
        let mut let_forms = vec![
            Form::new(FormKind::Symbol("let*".to_string()), span.clone()),
            binding_vec,
        ];
        for cond in &post_conds {
            let_forms.push(make_assert_call(cond, &span));
        }
        let_forms.push(percent);
        new_body.push(Form::new(FormKind::List(let_forms), span));
    }

    new_body
}

fn make_assert_call(cond: &Form, span: &cljrs_types::span::Span) -> Form {
    Form::new(
        FormKind::List(vec![
            Form::new(FormKind::Symbol("assert".to_string()), span.clone()),
            cond.clone(),
        ]),
        span.clone(),
    )
}

// ── fn / fn* ──────────────────────────────────────────────────────────────────

fn parse_params(params_vec: &[Form]) -> Result<(Vec<Form>, Option<Form>), LowerError> {
    let mut fixed = Vec::new();
    let mut rest: Option<Form> = None;
    let mut i = 0;
    while i < params_vec.len() {
        if params_vec[i].as_symbol() == Some("&") {
            i += 1;
            if i >= params_vec.len() {
                return Err(LowerError::MalformedSpecialForm(
                    "& must be followed by a parameter name".into(),
                ));
            }
            rest = Some(params_vec[i].clone());
            break;
        }
        fixed.push(params_vec[i].clone());
        i += 1;
    }
    Ok((fixed, rest))
}

struct AritySpec {
    fixed: Vec<Form>,
    rest: Option<Form>,
    body: Vec<Form>,
}

fn lower_fn(ctx: &mut LowerCtx, args: &[Form], is_async: bool) -> R {
    // Detect optional name.
    let (fn_name, body_start) = if let Some(s) = args.first().and_then(|f| f.as_symbol()) {
        (Some(s.to_string()), 1)
    } else {
        (None, 0)
    };

    let ns = ctx.ns().clone();

    // If the function is named and not already in scope as a local, create
    // a mutable self-reference var so recursive calls work.
    let self_var_reg: Option<VarId> = if let Some(ref fname) = fn_name {
        if ctx.lookup_local(fname).is_none() {
            let nil_val = ctx.emit_const(Const::Nil);
            let def_dst = ctx.fresh_var();
            ctx.emit(Inst::DefVar(
                def_dst,
                ns.clone(),
                Arc::from(fname.as_str()),
                nil_val,
            ));
            ctx.push_scope();
            ctx.bind_local(Arc::from(fname.as_str()), def_dst);
            Some(def_dst)
        } else {
            None
        }
    } else {
        None
    };

    // Capture only the enclosing locals the body actually references (after the
    // self-ref scope is pushed).  `collect_symbol_names` over-approximates the
    // free variables, so this only ever *removes* provably-unreferenced locals
    // — never a real capture.  Capturing every in-scope local (the previous
    // behaviour) inflates the compiled arity (captures + params), wasting
    // allocations and, past 16, exceeding the call trampoline's maximum.
    let all_locals = ctx.get_all_locals();
    let mut referenced: HashSet<&str> = HashSet::new();
    collect_symbol_names(&args[body_start..], &mut referenced);
    let (capture_names, capture_vars): (Vec<Arc<str>>, Vec<VarId>) = all_locals
        .iter()
        .filter(|(n, _)| referenced.contains(n.as_ref()))
        .map(|(n, v)| (n.clone(), *v))
        .unzip();

    // Pop self-ref scope now that captures are computed.
    if self_var_reg.is_some() {
        ctx.pop_scope();
    }

    let rest_args = &args[body_start..];

    // Parse arities: single [params] body... or multi ([params] body...) ...
    let raw_arities: Vec<AritySpec> = if !rest_args.is_empty() {
        if let Some(params_vec) = rest_args[0].as_vector() {
            // Single arity
            let (fixed, rest) = parse_params(params_vec)?;
            vec![AritySpec {
                fixed,
                rest,
                body: desugar_pre_post_conditions(&rest_args[1..]),
            }]
        } else {
            // Multi arity: each element is a list (params body...)
            rest_args
                .iter()
                .map(|arity_form| {
                    let Some(arity_parts) = arity_form.as_list() else {
                        return Err(LowerError::MalformedSpecialForm(
                            "fn* multi-arity: expected list".into(),
                        ));
                    };
                    let Some(params_vec) = arity_parts[0].as_vector() else {
                        return Err(LowerError::MalformedSpecialForm(
                            "fn* arity: first element must be param vector".into(),
                        ));
                    };
                    let (fixed, rest) = parse_params(params_vec)?;
                    Ok(AritySpec {
                        fixed,
                        rest,
                        body: desugar_pre_post_conditions(&arity_parts[1..]),
                    })
                })
                .collect::<Result<Vec<_>, _>>()?
        }
    } else {
        vec![AritySpec {
            fixed: vec![],
            rest: None,
            body: vec![],
        }]
    };

    let base_name = fn_name
        .clone()
        .unwrap_or_else(|| format!("__cljrs_anon_{}", fresh_global_name_id()));
    let fn_uid = fresh_global_name_id();

    let mut arity_fn_names: Vec<Arc<str>> = Vec::new();
    let mut param_counts: Vec<usize> = Vec::new();
    let mut is_variadic_flags: Vec<bool> = Vec::new();

    for (i, arity) in raw_arities.iter().enumerate() {
        let va_suffix = if arity.rest.is_some() { "_va" } else { "" };
        let arity_name: Arc<str> = Arc::from(format!(
            "__cljrs_fn_{ns}_{base_name}_{fn_uid}_arity{}{}",
            arity.fixed.len(),
            va_suffix
        ));
        arity_fn_names.push(arity_name.clone());
        param_counts.push(arity.fixed.len());
        is_variadic_flags.push(arity.rest.is_some());

        // Lower each arity as a subfunction.
        let subfn = lower_fn_arity(
            ctx,
            Some(arity_name),
            ns.clone(),
            &capture_names,
            &arity.fixed,
            arity.rest.as_ref(),
            &arity.body,
            is_async,
            fn_name.as_deref(),
        )?;
        ctx.add_subfunction(subfn);

        let _ = i;
    }

    let tmpl = ClosureTemplate {
        name: fn_name.as_deref().map(Arc::from),
        arity_fn_names,
        param_counts,
        is_variadic: is_variadic_flags,
        capture_names: capture_names.clone(),
    };

    let dst = ctx.fresh_var();
    ctx.emit(Inst::AllocClosure(dst, tmpl, capture_vars));

    // If we created a self-ref var, point it at the closure.
    if let Some(self_reg) = self_var_reg {
        ctx.emit(Inst::SetBang(self_reg, dst));
    }

    Ok(dst)
}

#[allow(clippy::too_many_arguments)]
fn lower_fn_arity(
    parent_ctx: &mut LowerCtx,
    arity_name: Option<Arc<str>>,
    ns: Arc<str>,
    capture_names: &[Arc<str>],
    fixed_params: &[Form],
    rest_param: Option<&Form>,
    body_forms: &[Form],
    is_async: bool,
    self_name: Option<&str>,
) -> Result<IrFunction, LowerError> {
    // Compute raw parameter info (gensym for destructuring patterns).
    struct ParamInfo {
        name: Arc<str>,
        pattern: Option<Form>,
        /// Scalar repr seed from a `^long`/`^double` hint, if any.
        repr: Option<crate::Repr>,
    }

    let param_infos: Vec<ParamInfo> = fixed_params
        .iter()
        .map(|p| {
            // Peel a `^hint` wrapper, recording the scalar repr seed; the inner
            // form is then handled as a plain symbol or destructuring pattern.
            let (metas, p) = p.peel_meta();
            let repr = metas.iter().find_map(|m| meta_tag_repr(m));
            if let FormKind::Symbol(s) = &p.kind {
                ParamInfo {
                    name: Arc::from(s.as_str()),
                    pattern: None,
                    repr,
                }
            } else {
                ParamInfo {
                    name: Arc::from(format!("__destructure_{}", fresh_global_name_id()).as_str()),
                    pattern: Some(p.clone()),
                    repr: None,
                }
            }
        })
        .collect();

    let rest_info: Option<ParamInfo> = rest_param.map(|p| {
        // A rest param binds a seq, so any hint carries no scalar repr; just
        // peel it so the inner symbol/pattern is handled correctly.
        let p = p.unmeta();
        if let FormKind::Symbol(s) = &p.kind {
            ParamInfo {
                name: Arc::from(s.as_str()),
                pattern: None,
                repr: None,
            }
        } else {
            ParamInfo {
                name: Arc::from(format!("__destructure_rest_{}", fresh_global_name_id()).as_str()),
                pattern: Some(p.clone()),
                repr: None,
            }
        }
    });

    // Build full param list: captures first, then fixed, then rest.
    let mut all_param_names: Vec<Arc<str>> = capture_names.to_vec();
    for info in &param_infos {
        all_param_names.push(info.name.clone());
    }
    if let Some(ref ri) = rest_info {
        all_param_names.push(ri.name.clone());
    }

    // A nested `fn*` is lowered in the same namespace as its parent, so it
    // inherits the parent's view of what that namespace shadows.
    let mut sub = LowerCtx::new(arity_name, ns).with_core_shadows(parent_ctx.core_shadows.clone());
    sub.is_async = is_async;

    // Bind all params.
    let mut bound_params: Vec<(Arc<str>, VarId)> = Vec::with_capacity(all_param_names.len());
    for pname in &all_param_names {
        let id = sub.fresh_var();
        sub.bind_local(pname.clone(), id);
        bound_params.push((pname.clone(), id));
    }

    // If the arity belongs to a named fn (e.g. `(fn g [] g)`), the self-name
    // capture arrives as a `Value::Var` cell (filled in by the outer SetBang).
    // Emit a Deref so that references to the name inside the body resolve to
    // the actual function value, giving pointer-equal identity on return.
    if let Some(sname) = self_name
        && let Some(cap_idx) = capture_names.iter().position(|n| n.as_ref() == sname)
    {
        let cap_var = bound_params[cap_idx].1;
        let deref_id = sub.fresh_var();
        sub.emit(Inst::Deref(deref_id, cap_var));
        sub.bind_local(Arc::from(sname), deref_id);
    }

    // User params (excluding captures) are the recur targets.
    let user_param_names: Vec<Arc<str>> = {
        let mut v: Vec<Arc<str>> = param_infos.iter().map(|pi| pi.name.clone()).collect();
        if let Some(ref ri) = rest_info {
            v.push(ri.name.clone());
        }
        v
    };

    // Set up implicit loop for recur support:
    // entry block → jump to header → phi nodes → body
    let init_block = sub.current_block_id();
    let init_vals: Vec<VarId> = user_param_names
        .iter()
        .map(|n| sub.lookup_local(n).unwrap())
        .collect();

    let header = sub.fresh_block();
    sub.finish_block(Terminator::Jump(header));
    sub.start_block(header);
    sub.push_scope();

    // Phi nodes for each user param.
    let phi_vars: Vec<VarId> = user_param_names
        .iter()
        .zip(init_vals.iter())
        .map(|(pname, &init_val)| {
            let phi_var = sub.fresh_var();
            sub.emit_phi(phi_var, vec![(init_block, init_val)]);
            sub.bind_local(pname.clone(), phi_var);
            phi_var
        })
        .collect();

    // Emit destructuring for pattern params.
    for info in &param_infos {
        if let Some(ref pat) = info.pattern {
            let gensym_var = sub.lookup_local(&info.name).unwrap();
            lower_destructure_binding(&mut sub, pat, gensym_var)?;
        }
    }
    if let Some(ref ri) = rest_info
        && let Some(ref pat) = ri.pattern
    {
        let mut gensym_var = sub.lookup_local(&ri.name).unwrap();
        if pat.is_kwargs_rest_pattern() {
            let normalized = sub.fresh_var();
            sub.emit(Inst::CallKnown(
                normalized,
                KnownFn::KwargsMap,
                vec![gensym_var],
            ));
            gensym_var = normalized;
        }
        lower_destructure_binding(&mut sub, pat, gensym_var)?;
    }

    // Push loop header for recur.
    sub.push_loop_header(header, phi_vars);

    let body_result = lower_body(&mut sub, body_forms)?;
    let body_exit = sub.current_block_id();

    sub.pop_loop_header();

    let exit_block = sub.fresh_block();
    sub.finish_block(Terminator::Jump(exit_block));
    sub.pop_scope();
    sub.start_block(exit_block);

    let exit_result = sub.fresh_var();
    sub.emit_phi(exit_result, vec![(body_exit, body_result)]);
    sub.finish_block(Terminator::Return(exit_result));

    // Static repr seeds, positional with `bound_params` (captures first, then
    // fixed params, then rest).  Captures and the rest param carry no scalar
    // hint, so they seed Boxed.
    if param_infos.iter().any(|pi| pi.repr.is_some()) {
        let mut seeds: Vec<crate::Repr> = vec![crate::Repr::Boxed; capture_names.len()];
        for pi in &param_infos {
            seeds.push(pi.repr.unwrap_or(crate::Repr::Boxed));
        }
        if rest_info.is_some() {
            seeds.push(crate::Repr::Boxed);
        }
        sub.seed_reprs = seeds;
    }

    // Propagate any subfunctions from the nested context to the parent.
    // (fn* inside fn* produces sub-subfunctions that belong to the tree.)
    let subfunctions = std::mem::take(&mut sub.subfunctions);
    let mut ir = sub.build(bound_params);
    ir.subfunctions = subfunctions;
    Ok(ir)
}

// ── await ─────────────────────────────────────────────────────────────────────

fn lower_await(ctx: &mut LowerCtx, args: &[Form]) -> R {
    if args.len() != 1 {
        return Err(LowerError::MalformedSpecialForm(
            "await expects exactly 1 argument".into(),
        ));
    }
    if !ctx.is_async {
        return Err(LowerError::MalformedSpecialForm(
            "await used outside an ^:async function — annotate the enclosing fn with ^:async"
                .into(),
        ));
    }
    let src = lower_form(ctx, &args[0])?;
    let dst = ctx.fresh_var();
    ctx.emit(Inst::Await { src, dst });
    Ok(dst)
}

// ── throw ─────────────────────────────────────────────────────────────────────

fn lower_throw(ctx: &mut LowerCtx, args: &[Form]) -> R {
    if args.len() != 1 {
        return Err(LowerError::MalformedSpecialForm(
            "throw expects 1 argument".into(),
        ));
    }
    let val = lower_form(ctx, &args[0])?;
    ctx.emit(Inst::Throw(val));
    ctx.finish_block(Terminator::Unreachable);

    let new_block = ctx.fresh_block();
    ctx.start_block(new_block);
    Ok(ctx.emit_const(Const::Nil))
}

// ── try ───────────────────────────────────────────────────────────────────────

fn lower_try(ctx: &mut LowerCtx, args: &[Form]) -> R {
    // Split into body forms, catch clause, finally clause.
    let body_forms: Vec<Form> = args
        .iter()
        .take_while(|f| !is_catch_or_finally(f))
        .cloned()
        .collect();

    let catch_form = args.iter().find(|f| {
        f.as_list()
            .and_then(|p| p.first())
            .and_then(|h| h.as_symbol())
            == Some("catch")
    });

    let finally_form = args.iter().find(|f| {
        f.as_list()
            .and_then(|p| p.first())
            .and_then(|h| h.as_symbol())
            == Some("finally")
    });

    let ns = ctx.ns().clone();
    let all_locals = ctx.get_all_locals();
    let capture_names: Vec<Arc<str>> = all_locals.iter().map(|(n, _)| n.clone()).collect();
    let capture_vars: Vec<VarId> = all_locals.iter().map(|(_, v)| *v).collect();

    // Body closure.
    let body_name: Arc<str> =
        Arc::from(format!("__cljrs_try_body_{}", fresh_global_name_id()).as_str());
    let body_fn_ir = lower_fn_arity(
        ctx,
        Some(body_name.clone()),
        ns.clone(),
        &capture_names,
        &[],
        None,
        &body_forms,
        false,
        None,
    )?;
    ctx.add_subfunction(body_fn_ir);
    let body_closure = ctx.fresh_var();
    ctx.emit(Inst::AllocClosure(
        body_closure,
        ClosureTemplate {
            name: None,
            arity_fn_names: vec![body_name],
            param_counts: vec![0],
            is_variadic: vec![false],
            capture_names: capture_names.clone(),
        },
        capture_vars.clone(),
    ));

    // Catch closure.
    let catch_closure = if let Some(cf) = catch_form {
        if let Some(cp) = cf.as_list() {
            let catch_sym = cp
                .get(2)
                .and_then(|f| f.as_symbol())
                .unwrap_or("e")
                .to_string();
            let catch_body = if cp.len() > 3 {
                cp[3..].to_vec()
            } else {
                vec![]
            };
            let catch_name: Arc<str> =
                Arc::from(format!("__cljrs_try_catch_{}", fresh_global_name_id()).as_str());
            let catch_params = vec![Form::new(
                FormKind::Symbol(catch_sym),
                cljrs_types::span::Span::new(Arc::new("<try>".to_string()), 0, 0, 1, 1),
            )];
            let catch_fn_ir = lower_fn_arity(
                ctx,
                Some(catch_name.clone()),
                ns.clone(),
                &capture_names,
                &catch_params,
                None,
                &catch_body,
                false,
                None,
            )?;
            ctx.add_subfunction(catch_fn_ir);
            let dst = ctx.fresh_var();
            ctx.emit(Inst::AllocClosure(
                dst,
                ClosureTemplate {
                    name: None,
                    arity_fn_names: vec![catch_name],
                    param_counts: vec![1],
                    is_variadic: vec![false],
                    capture_names: capture_names.clone(),
                },
                capture_vars.clone(),
            ));
            dst
        } else {
            ctx.emit_const(Const::Nil)
        }
    } else {
        ctx.emit_const(Const::Nil)
    };

    // Finally closure.
    let finally_closure = if let Some(ff) = finally_form {
        if let Some(fp) = ff.as_list() {
            let fin_body = fp[1..].to_vec();
            let fin_name: Arc<str> =
                Arc::from(format!("__cljrs_try_finally_{}", fresh_global_name_id()).as_str());
            let fin_fn_ir = lower_fn_arity(
                ctx,
                Some(fin_name.clone()),
                ns.clone(),
                &capture_names,
                &[],
                None,
                &fin_body,
                false,
                None,
            )?;
            ctx.add_subfunction(fin_fn_ir);
            let dst = ctx.fresh_var();
            ctx.emit(Inst::AllocClosure(
                dst,
                ClosureTemplate {
                    name: None,
                    arity_fn_names: vec![fin_name],
                    param_counts: vec![0],
                    is_variadic: vec![false],
                    capture_names: capture_names.clone(),
                },
                capture_vars.clone(),
            ));
            dst
        } else {
            ctx.emit_const(Const::Nil)
        }
    } else {
        ctx.emit_const(Const::Nil)
    };

    let result = ctx.fresh_var();
    ctx.emit(Inst::CallKnown(
        result,
        KnownFn::TryCatchFinally,
        vec![body_closure, catch_closure, finally_closure],
    ));
    Ok(result)
}

fn is_catch_or_finally(form: &Form) -> bool {
    if let FormKind::List(p) = &form.kind
        && let Some(FormKind::Symbol(s)) = p.first().map(|f| &f.kind)
    {
        return s == "catch" || s == "finally";
    }
    false
}

// ── binding ───────────────────────────────────────────────────────────────────

fn lower_binding(ctx: &mut LowerCtx, args: &[Form]) -> R {
    if args.is_empty() {
        return Err(LowerError::MalformedSpecialForm(
            "binding requires a binding vector".into(),
        ));
    }
    let Some(bindings) = args[0].as_vector() else {
        return Err(LowerError::MalformedSpecialForm(
            "binding bindings must be a vector".into(),
        ));
    };
    if bindings.len() % 2 != 0 {
        return Err(LowerError::MalformedSpecialForm(
            "binding requires even number of forms".into(),
        ));
    }

    // Evaluate binding pairs: Var object + value.
    let mut flat_bindings: Vec<VarId> = Vec::new();
    let mut i = 0;
    while i + 1 < bindings.len() {
        let Some(sym_str) = bindings[i].as_symbol() else {
            return Err(LowerError::MalformedSpecialForm(
                "binding var must be a symbol".into(),
            ));
        };
        let (var_ns, var_name) = split_sym(sym_str, ctx.ns());
        let var_dst = ctx.fresh_var();
        ctx.emit(Inst::LoadVar(var_dst, var_ns, var_name));

        let val_var = lower_form(ctx, &bindings[i + 1])?;
        flat_bindings.push(var_dst);
        flat_bindings.push(val_var);
        i += 2;
    }

    // Build the body as a closure.
    let ns = ctx.ns().clone();
    let all_locals = ctx.get_all_locals();
    let capture_names: Vec<Arc<str>> = all_locals.iter().map(|(n, _)| n.clone()).collect();
    let capture_vars: Vec<VarId> = all_locals.iter().map(|(_, v)| *v).collect();

    let body_name: Arc<str> =
        Arc::from(format!("__cljrs_binding_body_{}", fresh_global_name_id()).as_str());
    let body_fn_ir = lower_fn_arity(
        ctx,
        Some(body_name.clone()),
        ns,
        &capture_names,
        &[],
        None,
        &args[1..],
        false,
        None,
    )?;
    ctx.add_subfunction(body_fn_ir);
    let body_closure = ctx.fresh_var();
    ctx.emit(Inst::AllocClosure(
        body_closure,
        ClosureTemplate {
            name: None,
            arity_fn_names: vec![body_name],
            param_counts: vec![0],
            is_variadic: vec![false],
            capture_names,
        },
        capture_vars,
    ));

    flat_bindings.push(body_closure);
    let result = ctx.fresh_var();
    ctx.emit(Inst::CallKnown(
        result,
        KnownFn::WithBindings,
        flat_bindings,
    ));
    Ok(result)
}

// ── letfn ─────────────────────────────────────────────────────────────────────

fn lower_letfn(ctx: &mut LowerCtx, args: &[Form]) -> R {
    if args.len() < 2 {
        return Err(LowerError::MalformedSpecialForm(
            "letfn requires bindings and body".into(),
        ));
    }
    let Some(bindings) = args[0].as_vector() else {
        return Err(LowerError::MalformedSpecialForm(
            "letfn bindings must be a vector".into(),
        ));
    };

    let ns = ctx.ns().clone();

    struct LetfnBinding {
        name: Arc<str>,
        params: Form,
        body: Vec<Form>,
    }

    let parsed: Vec<LetfnBinding> = bindings
        .iter()
        .map(|b| {
            let Some(parts) = b.as_list() else {
                return Err(LowerError::MalformedSpecialForm(
                    "letfn binding must be a list".into(),
                ));
            };
            let Some(sym) = parts[0].as_symbol() else {
                return Err(LowerError::MalformedSpecialForm(
                    "letfn binding name must be a symbol".into(),
                ));
            };
            if parts.len() < 2 {
                return Err(LowerError::MalformedSpecialForm(
                    "letfn binding needs params".into(),
                ));
            }
            Ok(LetfnBinding {
                name: Arc::from(sym),
                params: parts[1].clone(),
                body: parts[2..].to_vec(),
            })
        })
        .collect::<Result<_, _>>()?;

    // 1. Create a DefVar cell for each binding, initialised to nil.
    let var_regs: Vec<VarId> = parsed
        .iter()
        .map(|p| {
            let nil_val = ctx.emit_const(Const::Nil);
            let dst = ctx.fresh_var();
            ctx.emit(Inst::DefVar(dst, ns.clone(), p.name.clone(), nil_val));
            dst
        })
        .collect();

    // 2. Bind each name → its Var object so closures capture the cell.
    ctx.push_scope();
    for (p, &var_reg) in parsed.iter().zip(var_regs.iter()) {
        ctx.bind_local(p.name.clone(), var_reg);
    }

    // 3. Compile each closure with the Var-refs in scope.
    let closures: Vec<VarId> = parsed
        .iter()
        .map(|p| {
            // Build (fn name params body...) args.
            let fn_args_forms: Vec<Form> = {
                let name_form = Form::new(
                    FormKind::Symbol(p.name.to_string()),
                    cljrs_types::span::Span::new(Arc::new("<letfn>".to_string()), 0, 0, 1, 1),
                );
                let mut v = vec![name_form, p.params.clone()];
                v.extend(p.body.clone());
                v
            };
            lower_fn(ctx, &fn_args_forms, false)
        })
        .collect::<Result<_, _>>()?;

    // 4. Pop the Var-ref scope — closures have already captured them.
    ctx.pop_scope();

    // 5. Fill each Var with its closure.
    for (&var_reg, &closure) in var_regs.iter().zip(closures.iter()) {
        ctx.emit(Inst::SetBang(var_reg, closure));
    }

    // 6. Bind names to resolved function values for the body.
    ctx.push_scope();
    for (p, &var_reg) in parsed.iter().zip(var_regs.iter()) {
        let fn_val = ctx.fresh_var();
        ctx.emit(Inst::Deref(fn_val, var_reg));
        ctx.bind_local(p.name.clone(), fn_val);
    }

    let result = lower_body(ctx, &args[1..])?;
    ctx.pop_scope();
    Ok(result)
}

// ── with-out-str ──────────────────────────────────────────────────────────────

fn lower_with_out_str(ctx: &mut LowerCtx, body_forms: &[Form]) -> R {
    let ns = ctx.ns().clone();
    let all_locals = ctx.get_all_locals();
    let capture_names: Vec<Arc<str>> = all_locals.iter().map(|(n, _)| n.clone()).collect();
    let capture_vars: Vec<VarId> = all_locals.iter().map(|(_, v)| *v).collect();

    let body_name: Arc<str> =
        Arc::from(format!("__cljrs_with_out_str_{}", fresh_global_name_id()).as_str());
    let body_fn_ir = lower_fn_arity(
        ctx,
        Some(body_name.clone()),
        ns,
        &capture_names,
        &[],
        None,
        body_forms,
        false,
        None,
    )?;
    ctx.add_subfunction(body_fn_ir);

    let body_closure = ctx.fresh_var();
    ctx.emit(Inst::AllocClosure(
        body_closure,
        ClosureTemplate {
            name: None,
            arity_fn_names: vec![body_name],
            param_counts: vec![0],
            is_variadic: vec![false],
            capture_names,
        },
        capture_vars,
    ));

    let result = ctx.fresh_var();
    ctx.emit(Inst::CallKnown(
        result,
        KnownFn::WithOutStr,
        vec![body_closure],
    ));
    Ok(result)
}

// ── set! ──────────────────────────────────────────────────────────────────────

fn lower_set_bang(ctx: &mut LowerCtx, args: &[Form]) -> R {
    if args.len() != 2 {
        return Err(LowerError::MalformedSpecialForm(
            "set! expects 2 arguments".into(),
        ));
    }
    let FormKind::Symbol(sym_str) = &args[0].kind else {
        // A non-symbol target, e.g. `(set! (.-field inst) v)` — a deftype
        // mutable-field write. The IR var-store path cannot express it; decline
        // to lower so the method tree-walks (eval_set_bang handles it).
        return Err(LowerError::UnsupportedForm(
            "set! on a non-symbol target (deftype mutable field)".into(),
        ));
    };
    // A set! whose target is a LOCAL binding is a deftype mutable-field write
    // (the field is bound as a let* local in the synthesized method body). The
    // var-store path would silently target a global var; decline to lower so
    // the method tree-walks, where eval_set_bang updates the interior cell.
    if ctx.lookup_local(sym_str).is_some() {
        return Err(LowerError::UnsupportedForm(
            "set! on a local binding (deftype mutable field)".into(),
        ));
    }
    let (var_ns, var_name) = split_sym(sym_str, ctx.ns());
    let var_dst = ctx.fresh_var();
    ctx.emit(Inst::LoadVar(var_dst, var_ns, var_name));

    let val = lower_form(ctx, &args[1])?;
    ctx.emit(Inst::SetBang(var_dst, val));
    Ok(val)
}

// ── and / or ──────────────────────────────────────────────────────────────────

fn lower_and(ctx: &mut LowerCtx, args: &[Form]) -> R {
    match args.len() {
        0 => Ok(ctx.emit_const(Const::Bool(true))),
        1 => lower_form(ctx, &args[0]),
        _ => {
            let first_val = lower_form(ctx, &args[0])?;
            let rest_block = ctx.fresh_block();
            let join_block = ctx.fresh_block();
            let first_exit = ctx.current_block_id();

            ctx.finish_block(Terminator::Branch {
                cond: first_val,
                then_block: rest_block,
                else_block: join_block,
            });
            ctx.start_block(rest_block);

            let rest_val = lower_and(ctx, &args[1..])?;
            let rest_exit = ctx.current_block_id();
            ctx.finish_block(Terminator::Jump(join_block));

            ctx.start_block(join_block);
            let result = ctx.fresh_var();
            ctx.emit_phi(result, vec![(first_exit, first_val), (rest_exit, rest_val)]);
            Ok(result)
        }
    }
}

fn lower_or(ctx: &mut LowerCtx, args: &[Form]) -> R {
    match args.len() {
        0 => Ok(ctx.emit_const(Const::Nil)),
        1 => lower_form(ctx, &args[0]),
        _ => {
            let first_val = lower_form(ctx, &args[0])?;
            let rest_block = ctx.fresh_block();
            let join_block = ctx.fresh_block();
            let first_exit = ctx.current_block_id();

            // or: if truthy, short-circuit; else try rest.
            ctx.finish_block(Terminator::Branch {
                cond: first_val,
                then_block: join_block,
                else_block: rest_block,
            });
            ctx.start_block(rest_block);

            let rest_val = lower_or(ctx, &args[1..])?;
            let rest_exit = ctx.current_block_id();
            ctx.finish_block(Terminator::Jump(join_block));

            ctx.start_block(join_block);
            let result = ctx.fresh_var();
            ctx.emit_phi(result, vec![(first_exit, first_val), (rest_exit, rest_val)]);
            Ok(result)
        }
    }
}

// ── Call lowering ─────────────────────────────────────────────────────────────

fn lower_call(ctx: &mut LowerCtx, callee_form: &Form, arg_forms: &[Form]) -> R {
    let sym_name = callee_form.as_symbol();

    // Only a symbol that actually resolves to `clojure.core` here may be
    // inlined or turned into a `CallKnown`: a local, a parameter, a var this
    // namespace defs or refers from elsewhere, and an explicitly qualified
    // `other.ns/count` all name something else, and the tree-walker calls that
    // something else.  Lowering them as core's would make the answer depend on
    // which tier is running.
    let core_name = sym_name.and_then(|name| ctx.core_call_name(name));

    // Try inline expansions first.
    if let Some(bare) = core_name
        && let Some(result) = try_inline_expansion(ctx, bare, arg_forms)?
    {
        return Ok(result);
    }

    // Known function?
    if let Some(name) = sym_name
        && let Some(bare) = core_name
        && let Some(known) = resolve_known_core_fn(bare)
        // Division chooses its numeric category across all operands before
        // computing a result. Keep zero-arg and variadic calls on the builtin.
        && (known != KnownFn::Div || matches!(arg_forms.len(), 1 | 2))
    {
        // `lower_known_call` falls back to a dynamic call for unsupported
        // arities; it needs the symbol as written to resolve the var.
        return lower_known_call(ctx, known, name, arg_forms);
    }

    // Generic dynamic call.
    let callee = lower_form(ctx, callee_form)?;
    let arg_vars: Result<Vec<VarId>, _> = arg_forms.iter().map(|a| lower_form(ctx, a)).collect();
    let arg_vars = arg_vars?;
    let dst = ctx.fresh_var();
    ctx.emit(Inst::Call(dst, callee, arg_vars));
    Ok(dst)
}

fn lower_known_call(ctx: &mut LowerCtx, known: KnownFn, name: &str, arg_forms: &[Form]) -> R {
    // Special dispatch for variadic known functions.
    match &known {
        KnownFn::Apply => return lower_apply_call(ctx, arg_forms),

        KnownFn::Reduce2 => {
            // reduce dispatches by arity: 2→Reduce2, 3→Reduce3.
            let arg_vars: Result<Vec<VarId>, _> =
                arg_forms.iter().map(|a| lower_form(ctx, a)).collect();
            let arg_vars = arg_vars?;
            let kf = match arg_vars.len() {
                2 => KnownFn::Reduce2,
                3 => KnownFn::Reduce3,
                _ => {
                    let callee = lower_symbol(ctx, name)?;
                    let dst = ctx.fresh_var();
                    ctx.emit(Inst::Call(dst, callee, arg_vars));
                    return Ok(dst);
                }
            };
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, kf, arg_vars));
            return Ok(dst);
        }

        KnownFn::Into => {
            let arg_vars: Result<Vec<VarId>, _> =
                arg_forms.iter().map(|a| lower_form(ctx, a)).collect();
            let arg_vars = arg_vars?;
            let kf = match arg_vars.len() {
                2 => KnownFn::Into,
                3 => KnownFn::Into3,
                _ => {
                    let callee = lower_symbol(ctx, name)?;
                    let dst = ctx.fresh_var();
                    ctx.emit(Inst::Call(dst, callee, arg_vars));
                    return Ok(dst);
                }
            };
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, kf, arg_vars));
            return Ok(dst);
        }

        KnownFn::Range1 => {
            let arg_vars: Result<Vec<VarId>, _> =
                arg_forms.iter().map(|a| lower_form(ctx, a)).collect();
            let arg_vars = arg_vars?;
            let kf = match arg_vars.len() {
                1 => KnownFn::Range1,
                2 => KnownFn::Range2,
                3 => KnownFn::Range3,
                _ => {
                    let callee = lower_symbol(ctx, name)?;
                    let dst = ctx.fresh_var();
                    ctx.emit(Inst::Call(dst, callee, arg_vars));
                    return Ok(dst);
                }
            };
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, kf, arg_vars));
            return Ok(dst);
        }

        KnownFn::Partition2 => {
            let arg_vars: Result<Vec<VarId>, _> =
                arg_forms.iter().map(|a| lower_form(ctx, a)).collect();
            let arg_vars = arg_vars?;
            let kf = match arg_vars.len() {
                2 => KnownFn::Partition2,
                3 => KnownFn::Partition3,
                4 => KnownFn::Partition4,
                _ => {
                    let callee = lower_symbol(ctx, name)?;
                    let dst = ctx.fresh_var();
                    ctx.emit(Inst::Call(dst, callee, arg_vars));
                    return Ok(dst);
                }
            };
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, kf, arg_vars));
            return Ok(dst);
        }

        // Variadic: emit as-is, codegen uses stack-spill.
        KnownFn::Concat | KnownFn::Merge | KnownFn::Juxt | KnownFn::Comp | KnownFn::Partial => {
            let arg_vars: Result<Vec<VarId>, _> =
                arg_forms.iter().map(|a| lower_form(ctx, a)).collect();
            let arg_vars = arg_vars?;
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, known, arg_vars));
            return Ok(dst);
        }

        _ => {}
    }

    // Division reaches this path only for binary calls and unary reciprocals.
    if known == KnownFn::Div || is_binary_foldable(&known) {
        let arg_vars: Result<Vec<VarId>, _> =
            arg_forms.iter().map(|a| lower_form(ctx, a)).collect();
        let arg_vars = arg_vars?;
        return emit_binary_fold(ctx, known, arg_vars);
    }

    // Fixed-arity known call.
    let arg_vars: Result<Vec<VarId>, _> = arg_forms.iter().map(|a| lower_form(ctx, a)).collect();
    let arg_vars = arg_vars?;

    // Arity check for `pr` with 0 args.
    if known == KnownFn::Pr && arg_vars.is_empty() {
        let empty = ctx.emit_const(Const::Str(Arc::from("")));
        let dst = ctx.fresh_var();
        ctx.emit(Inst::CallKnown(dst, KnownFn::Pr, vec![empty]));
        return Ok(dst);
    }

    let expected = known_fn_arity(&known);
    if let Some(exp) = expected
        && arg_vars.len() != exp
    {
        // Arity mismatch — fall through to dynamic call.
        let callee = lower_symbol(ctx, name)?;
        let dst = ctx.fresh_var();
        ctx.emit(Inst::Call(dst, callee, arg_vars));
        return Ok(dst);
    }

    let dst = ctx.fresh_var();
    ctx.emit(Inst::CallKnown(dst, known, arg_vars));
    Ok(dst)
}

fn lower_apply_call(ctx: &mut LowerCtx, arg_forms: &[Form]) -> R {
    if arg_forms.len() < 2 {
        return Err(LowerError::MalformedSpecialForm(
            "apply requires at least 2 arguments".into(),
        ));
    }
    let arg_vars: Result<Vec<VarId>, _> = arg_forms.iter().map(|a| lower_form(ctx, a)).collect();
    let arg_vars = arg_vars?;

    if arg_vars.len() == 2 {
        let dst = ctx.fresh_var();
        ctx.emit(Inst::CallKnown(dst, KnownFn::Apply, arg_vars));
        return Ok(dst);
    }

    // Multi-arg: (apply f a b c arglist) → prepend a,b,c to arglist via cons.
    let f_var = arg_vars[0];
    let fixed_args = &arg_vars[1..arg_vars.len() - 1];
    let arglist_var = *arg_vars.last().unwrap();

    let combined = fixed_args.iter().rev().fold(arglist_var, |tail, &fixed| {
        let dst = ctx.fresh_var();
        ctx.emit(Inst::CallKnown(dst, KnownFn::Cons, vec![fixed, tail]));
        dst
    });

    let dst = ctx.fresh_var();
    ctx.emit(Inst::CallKnown(dst, KnownFn::Apply, vec![f_var, combined]));
    Ok(dst)
}

// ── Binary folding ────────────────────────────────────────────────────────────

fn is_binary_foldable(kf: &KnownFn) -> bool {
    matches!(
        kf,
        KnownFn::Add
            | KnownFn::Sub
            | KnownFn::Mul
            | KnownFn::Rem
            | KnownFn::Mod
            | KnownFn::Eq
            | KnownFn::Lt
            | KnownFn::Gt
            | KnownFn::Lte
            | KnownFn::Gte
            | KnownFn::UncheckedAdd
            | KnownFn::UncheckedSub
            | KnownFn::UncheckedMul
    )
}

fn is_comparison(kf: &KnownFn) -> bool {
    matches!(
        kf,
        KnownFn::Eq | KnownFn::Lt | KnownFn::Gt | KnownFn::Lte | KnownFn::Gte
    )
}

fn emit_binary_fold(ctx: &mut LowerCtx, kf: KnownFn, args: Vec<VarId>) -> R {
    match args.len() {
        0 => match &kf {
            KnownFn::Add => Ok(ctx.emit_const(Const::Long(0))),
            KnownFn::Mul => Ok(ctx.emit_const(Const::Long(1))),
            _ => Err(LowerError::MalformedSpecialForm(format!(
                "wrong number of args (0) for {:?}",
                kf
            ))),
        },
        1 => match &kf {
            KnownFn::Add | KnownFn::Mul => Ok(args[0]),
            KnownFn::Sub => {
                let zero = ctx.emit_const(Const::Long(0));
                let dst = ctx.fresh_var();
                ctx.emit(Inst::CallKnown(dst, KnownFn::Sub, vec![zero, args[0]]));
                Ok(dst)
            }
            KnownFn::Div => {
                let one = ctx.emit_const(Const::Long(1));
                let dst = ctx.fresh_var();
                ctx.emit(Inst::CallKnown(dst, KnownFn::Div, vec![one, args[0]]));
                Ok(dst)
            }
            _ if is_comparison(&kf) => Ok(ctx.emit_const(Const::Bool(true))),
            _ => {
                let dst = ctx.fresh_var();
                ctx.emit(Inst::CallKnown(dst, kf, args));
                Ok(dst)
            }
        },
        2 => {
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, kf, args));
            Ok(dst)
        }
        _ => {
            if is_comparison(&kf) {
                emit_comparison_chain(ctx, kf, args)
            } else {
                // Left-fold: (+ (+ a b) c)
                let first = args[0];

                args[1..].iter().try_fold(first, |prev, &next| {
                    let dst = ctx.fresh_var();
                    ctx.emit(Inst::CallKnown(dst, kf.clone(), vec![prev, next]));
                    Ok(dst)
                })
            }
        }
    }
}

fn emit_comparison_chain(ctx: &mut LowerCtx, kf: KnownFn, args: Vec<VarId>) -> R {
    // (< a b c) → (and (< a b) (< b c))
    let merge_block = ctx.fresh_block();
    let mut predecessors: Vec<(BlockId, VarId)> = Vec::new();

    let pairs: Vec<(VarId, VarId)> = args.windows(2).map(|w| (w[0], w[1])).collect();
    let last_idx = pairs.len() - 1;

    for (i, (a, b)) in pairs.iter().enumerate() {
        let cmp_dst = ctx.fresh_var();
        ctx.emit(Inst::CallKnown(cmp_dst, kf.clone(), vec![*a, *b]));

        if i == last_idx {
            let last_exit = ctx.current_block_id();
            ctx.finish_block(Terminator::Jump(merge_block));
            ctx.start_block(merge_block);
            let result = ctx.fresh_var();
            predecessors.push((last_exit, cmp_dst));
            ctx.emit_phi(result, predecessors);
            return Ok(result);
        } else {
            let next_block = ctx.fresh_block();
            let false_exit = ctx.current_block_id();
            let false_val = ctx.emit_const(Const::Bool(false));
            ctx.finish_block(Terminator::Branch {
                cond: cmp_dst,
                then_block: next_block,
                else_block: merge_block,
            });
            predecessors.push((false_exit, false_val));
            ctx.start_block(next_block);
        }
    }

    // Unreachable if pairs is empty, but satisfy the compiler.
    Ok(ctx.emit_const(Const::Bool(true)))
}

// ── Inline expansions ─────────────────────────────────────────────────────────

/// Expand a `clojure.core` call into IR directly, or `None` when the name has
/// no inline expansion.  `core_name` is the bare core name the call site
/// resolves to (see `LowerCtx::core_call_name`), never a raw symbol.
fn try_inline_expansion(
    ctx: &mut LowerCtx,
    core_name: &str,
    args: &[Form],
) -> Result<Option<VarId>, LowerError> {
    match core_name {
        "inc" => {
            let x = lower_form(
                ctx,
                args.first().ok_or_else(|| malformed("inc needs 1 arg"))?,
            )?;
            let one = ctx.emit_const(Const::Long(1));
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, KnownFn::Add, vec![x, one]));
            Ok(Some(dst))
        }
        "dec" => {
            let x = lower_form(
                ctx,
                args.first().ok_or_else(|| malformed("dec needs 1 arg"))?,
            )?;
            let one = ctx.emit_const(Const::Long(1));
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, KnownFn::Sub, vec![x, one]));
            Ok(Some(dst))
        }
        "unchecked-inc" | "unchecked-inc-int" => {
            let x = lower_form(
                ctx,
                args.first()
                    .ok_or_else(|| malformed("unchecked-inc needs 1 arg"))?,
            )?;
            let one = ctx.emit_const(Const::Long(1));
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, KnownFn::UncheckedAdd, vec![x, one]));
            Ok(Some(dst))
        }
        "unchecked-dec" | "unchecked-dec-int" => {
            let x = lower_form(
                ctx,
                args.first()
                    .ok_or_else(|| malformed("unchecked-dec needs 1 arg"))?,
            )?;
            let one = ctx.emit_const(Const::Long(1));
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, KnownFn::UncheckedSub, vec![x, one]));
            Ok(Some(dst))
        }
        "unchecked-negate" | "unchecked-negate-int" => {
            let x = lower_form(
                ctx,
                args.first()
                    .ok_or_else(|| malformed("unchecked-negate needs 1 arg"))?,
            )?;
            let zero = ctx.emit_const(Const::Long(0));
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, KnownFn::UncheckedSub, vec![zero, x]));
            Ok(Some(dst))
        }
        "not" => {
            let x = lower_form(
                ctx,
                args.first().ok_or_else(|| malformed("not needs 1 arg"))?,
            )?;
            Ok(Some(emit_not(ctx, x)))
        }
        "not=" => {
            let a = lower_form(
                ctx,
                args.first().ok_or_else(|| malformed("not= needs 2 args"))?,
            )?;
            let b = lower_form(
                ctx,
                args.get(1).ok_or_else(|| malformed("not= needs 2 args"))?,
            )?;
            let eq = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(eq, KnownFn::Eq, vec![a, b]));
            Ok(Some(emit_not(ctx, eq)))
        }
        "zero?" => {
            let x = lower_form(
                ctx,
                args.first().ok_or_else(|| malformed("zero? needs 1 arg"))?,
            )?;
            let zero = ctx.emit_const(Const::Long(0));
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, KnownFn::Eq, vec![x, zero]));
            Ok(Some(dst))
        }
        "pos?" => {
            let x = lower_form(
                ctx,
                args.first().ok_or_else(|| malformed("pos? needs 1 arg"))?,
            )?;
            let zero = ctx.emit_const(Const::Long(0));
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, KnownFn::Gt, vec![x, zero]));
            Ok(Some(dst))
        }
        "neg?" => {
            let x = lower_form(
                ctx,
                args.first().ok_or_else(|| malformed("neg? needs 1 arg"))?,
            )?;
            let zero = ctx.emit_const(Const::Long(0));
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, KnownFn::Lt, vec![x, zero]));
            Ok(Some(dst))
        }
        "even?" => {
            let x = lower_form(
                ctx,
                args.first().ok_or_else(|| malformed("even? needs 1 arg"))?,
            )?;
            let two = ctx.emit_const(Const::Long(2));
            let rem = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(rem, KnownFn::Rem, vec![x, two]));
            let zero = ctx.emit_const(Const::Long(0));
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, KnownFn::Eq, vec![rem, zero]));
            Ok(Some(dst))
        }
        "odd?" => {
            let x = lower_form(
                ctx,
                args.first().ok_or_else(|| malformed("odd? needs 1 arg"))?,
            )?;
            let two = ctx.emit_const(Const::Long(2));
            let rem = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(rem, KnownFn::Rem, vec![x, two]));
            let zero = ctx.emit_const(Const::Long(0));
            let eq = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(eq, KnownFn::Eq, vec![rem, zero]));
            Ok(Some(emit_not(ctx, eq)))
        }
        "true?" => {
            let x = lower_form(
                ctx,
                args.first().ok_or_else(|| malformed("true? needs 1 arg"))?,
            )?;
            let t = ctx.emit_const(Const::Bool(true));
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, KnownFn::Identical, vec![x, t]));
            Ok(Some(dst))
        }
        "false?" => {
            let x = lower_form(
                ctx,
                args.first()
                    .ok_or_else(|| malformed("false? needs 1 arg"))?,
            )?;
            let f = ctx.emit_const(Const::Bool(false));
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, KnownFn::Identical, vec![x, f]));
            Ok(Some(dst))
        }
        "max" => {
            let a = lower_form(
                ctx,
                args.first().ok_or_else(|| malformed("max needs 2 args"))?,
            )?;
            let b = lower_form(
                ctx,
                args.get(1).ok_or_else(|| malformed("max needs 2 args"))?,
            )?;
            Ok(Some(emit_max(ctx, a, b)))
        }
        "min" => {
            let a = lower_form(
                ctx,
                args.first().ok_or_else(|| malformed("min needs 2 args"))?,
            )?;
            let b = lower_form(
                ctx,
                args.get(1).ok_or_else(|| malformed("min needs 2 args"))?,
            )?;
            Ok(Some(emit_min(ctx, a, b)))
        }
        "empty?" => {
            let x = lower_form(
                ctx,
                args.first()
                    .ok_or_else(|| malformed("empty? needs 1 arg"))?,
            )?;
            let seq_dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(seq_dst, KnownFn::Seq, vec![x]));
            let dst = ctx.fresh_var();
            ctx.emit(Inst::CallKnown(dst, KnownFn::IsNil, vec![seq_dst]));
            Ok(Some(dst))
        }
        _ => Ok(None),
    }
}

fn emit_not(ctx: &mut LowerCtx, x: VarId) -> VarId {
    let then_block = ctx.fresh_block();
    let else_block = ctx.fresh_block();
    let join_block = ctx.fresh_block();

    ctx.finish_block(Terminator::Branch {
        cond: x,
        then_block,
        else_block,
    });

    ctx.start_block(then_block);
    let false_val = ctx.emit_const(Const::Bool(false));
    let then_exit = ctx.current_block_id();
    ctx.finish_block(Terminator::Jump(join_block));

    ctx.start_block(else_block);
    let true_val = ctx.emit_const(Const::Bool(true));
    let else_exit = ctx.current_block_id();
    ctx.finish_block(Terminator::Jump(join_block));

    ctx.start_block(join_block);
    let dst = ctx.fresh_var();
    ctx.emit_phi(dst, vec![(then_exit, false_val), (else_exit, true_val)]);
    dst
}

fn emit_max(ctx: &mut LowerCtx, a: VarId, b: VarId) -> VarId {
    let cmp = ctx.fresh_var();
    ctx.emit(Inst::CallKnown(cmp, KnownFn::Gt, vec![a, b]));
    let then_block = ctx.fresh_block();
    let else_block = ctx.fresh_block();
    let join_block = ctx.fresh_block();
    ctx.finish_block(Terminator::Branch {
        cond: cmp,
        then_block,
        else_block,
    });
    ctx.start_block(then_block);
    let then_exit = ctx.current_block_id();
    ctx.finish_block(Terminator::Jump(join_block));
    ctx.start_block(else_block);
    let else_exit = ctx.current_block_id();
    ctx.finish_block(Terminator::Jump(join_block));
    ctx.start_block(join_block);
    let dst = ctx.fresh_var();
    ctx.emit_phi(dst, vec![(then_exit, a), (else_exit, b)]);
    dst
}

fn emit_min(ctx: &mut LowerCtx, a: VarId, b: VarId) -> VarId {
    let cmp = ctx.fresh_var();
    ctx.emit(Inst::CallKnown(cmp, KnownFn::Lt, vec![a, b]));
    let then_block = ctx.fresh_block();
    let else_block = ctx.fresh_block();
    let join_block = ctx.fresh_block();
    ctx.finish_block(Terminator::Branch {
        cond: cmp,
        then_block,
        else_block,
    });
    ctx.start_block(then_block);
    let then_exit = ctx.current_block_id();
    ctx.finish_block(Terminator::Jump(join_block));
    ctx.start_block(else_block);
    let else_exit = ctx.current_block_id();
    ctx.finish_block(Terminator::Jump(join_block));
    ctx.start_block(join_block);
    let dst = ctx.fresh_var();
    ctx.emit_phi(dst, vec![(then_exit, a), (else_exit, b)]);
    dst
}

// ── Quote lowering ────────────────────────────────────────────────────────────

fn lower_quote(ctx: &mut LowerCtx, form: &Form) -> R {
    match &form.kind {
        FormKind::Nil => Ok(ctx.emit_const(Const::Nil)),
        FormKind::Bool(b) => Ok(ctx.emit_const(Const::Bool(*b))),
        FormKind::Int(n) => Ok(ctx.emit_const(Const::Long(*n))),
        FormKind::Float(f) => Ok(ctx.emit_const(Const::Double(*f))),
        FormKind::Str(s) => Ok(ctx.emit_const(Const::Str(Arc::from(s.as_str())))),
        FormKind::Char(c) => Ok(ctx.emit_const(Const::Char(*c))),
        FormKind::Keyword(s) => Ok(ctx.emit_const(Const::Keyword(Arc::from(s.as_str())))),
        FormKind::AutoKeyword(s) => {
            let full = auto_qualified(ctx, s, "keyword")?;
            Ok(ctx.emit_const(Const::Keyword(Arc::from(full.as_str()))))
        }
        FormKind::Symbol(s) => Ok(ctx.emit_const(Const::Symbol(Arc::from(s.as_str())))),
        // `'^m F`: the annotation is data. Whether it lands is decidable here —
        // inside `quote` every form is a literal, so the `IObj` test is a
        // question about the form, not about a runtime value.
        FormKind::Meta(meta, inner) => {
            let value = lower_quote(ctx, inner)?;
            // Expand the annotation even when the value cannot carry it: the
            // tree-walker rejects a malformed annotation *before* it decides
            // whether to attach, so returning early here would make `'^42 42`
            // an error in one tier and `nil` in the other.
            let annotation = lower_quote_annotation(ctx, meta)?;
            if !inner.quoted_value_supports_meta() {
                return Ok(value);
            }
            let existing = call_core(ctx, "meta", vec![value])?;
            let merged = call_core(ctx, "merge", vec![existing, annotation])?;
            call_core(ctx, "with-meta", vec![value, merged])
        }
        FormKind::Vector(elems) => {
            let vars: Result<Vec<VarId>, _> = elems.iter().map(|e| lower_quote(ctx, e)).collect();
            let vars = vars?;
            let dst = ctx.fresh_var();
            ctx.emit(Inst::AllocVector(dst, vars));
            Ok(dst)
        }
        FormKind::List(elems) => {
            let vars: Result<Vec<VarId>, _> = elems.iter().map(|e| lower_quote(ctx, e)).collect();
            let vars = vars?;
            let dst = ctx.fresh_var();
            ctx.emit(Inst::AllocList(dst, vars));
            Ok(dst)
        }
        FormKind::Map(pairs) => {
            let mut kv: Vec<(VarId, VarId)> = Vec::with_capacity(pairs.len() / 2);
            let mut i = 0;
            while i + 1 < pairs.len() {
                let k = lower_quote(ctx, &pairs[i])?;
                let v = lower_quote(ctx, &pairs[i + 1])?;
                kv.push((k, v));
                i += 2;
            }
            let dst = ctx.fresh_var();
            ctx.emit(Inst::AllocMap(dst, kv));
            Ok(dst)
        }
        FormKind::Set(elems) => {
            let vars: Result<Vec<VarId>, _> = elems.iter().map(|e| lower_quote(ctx, e)).collect();
            let vars = vars?;
            let dst = ctx.fresh_var();
            ctx.emit(Inst::AllocSet(dst, vars));
            Ok(dst)
        }
        _ => Err(LowerError::UnsupportedForm(format!(
            "unsupported form in quote: {:?}",
            form.kind
        ))),
    }
}

// ── Symbol resolution ─────────────────────────────────────────────────────────

fn lower_symbol(ctx: &mut LowerCtx, name: &str) -> R {
    // Check locals first.
    if let Some(local) = ctx.lookup_local(name) {
        return Ok(local);
    }
    // Global reference.
    let (ns, sym_name) = split_sym(name, ctx.ns());
    let dst = ctx.fresh_var();
    ctx.emit(Inst::LoadGlobal(dst, ns, sym_name));
    Ok(dst)
}

// ── Utilities ─────────────────────────────────────────────────────────────────

/// Split `"ns/name"` into `(Arc<str>, Arc<str>)`. If there is no `/`,
/// uses the current context namespace as the namespace part.
fn split_sym(s: &str, current_ns: &Arc<str>) -> (Arc<str>, Arc<str>) {
    // Special case: "/" is the division operator, not a namespace separator.
    if s == "/" {
        return (current_ns.clone(), Arc::from("/"));
    }
    match s.find('/') {
        Some(pos) => {
            let ns_part = &s[..pos];
            // Inside a versioned namespace ("base@hash"), a qualified
            // self-reference written with the base name ("base/x") must
            // resolve at the pinned commit, i.e. inside the versioned
            // namespace itself — mirroring the tree-walker's eval_symbol.
            if let Some(base) = versioned_ns_base(current_ns)
                && ns_part == base
            {
                return (current_ns.clone(), Arc::from(&s[pos + 1..]));
            }
            (Arc::from(ns_part), Arc::from(&s[pos + 1..]))
        }
        None => (current_ns.clone(), Arc::from(s)),
    }
}

/// Split `s` into an optional namespace and a bare name on the first `/`,
/// with no namespace defaulting (unlike `split_sym`). Mirrors
/// `cljrs_value::keyword::Keyword::parse` / `Symbol::parse` (cljrs-ir cannot
/// depend on cljrs-value).
fn split_ns_name(s: &str) -> (Option<&str>, &str) {
    match s.find('/') {
        Some(idx) if idx > 0 && idx < s.len() - 1 => (Some(&s[..idx]), &s[idx + 1..]),
        _ => (None, s),
    }
}

/// If `ns` is a versioned namespace name (`"base@<7-40 hex>"`), return the
/// base part.  Mirrors `cljrs_value::symbol::split_version` (cljrs-ir cannot
/// depend on cljrs-value).
fn versioned_ns_base(ns: &str) -> Option<&str> {
    let pos = ns.rfind('@')?;
    let hash = &ns[pos + 1..];
    if (7..=40).contains(&hash.len()) && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(&ns[..pos])
    } else {
        None
    }
}

fn malformed(msg: &str) -> LowerError {
    LowerError::MalformedSpecialForm(msg.to_string())
}

/// Expected fixed arity for known functions, or `None` for variadic/multi-arity.
fn known_fn_arity(kf: &KnownFn) -> Option<usize> {
    match kf {
        KnownFn::Get => Some(2),
        KnownFn::Count => Some(1),
        KnownFn::First => Some(1),
        KnownFn::Rest => Some(1),
        KnownFn::Next => Some(1),
        KnownFn::Assoc => Some(3),
        KnownFn::Conj => Some(2),
        KnownFn::Dissoc => Some(2),
        KnownFn::Disj => Some(2),
        KnownFn::Nth => Some(2),
        KnownFn::Aget => Some(2),
        KnownFn::Aset => Some(3),
        KnownFn::Alength => Some(1),
        KnownFn::Contains => Some(2),
        KnownFn::Cons => Some(2),
        KnownFn::Seq => Some(1),
        KnownFn::LazySeq => Some(1),
        KnownFn::Deref => Some(1),
        KnownFn::AtomDeref => Some(1),
        KnownFn::AtomReset => Some(2),
        KnownFn::IsNil => Some(1),
        KnownFn::IsVector => Some(1),
        KnownFn::IsMap => Some(1),
        KnownFn::IsSeq => Some(1),
        KnownFn::Identical => Some(2),
        KnownFn::Pr => Some(1),
        KnownFn::Apply => Some(2),
        KnownFn::Transient => Some(1),
        KnownFn::AssocBang => Some(3),
        KnownFn::ConjBang => Some(2),
        KnownFn::PersistentBang => Some(1),
        KnownFn::TryCatchFinally => Some(3),
        KnownFn::WithOutStr => Some(1),
        KnownFn::Reduce2 => Some(2),
        KnownFn::Reduce3 => Some(3),
        KnownFn::Map => Some(2),
        KnownFn::Filter => Some(2),
        KnownFn::Mapv => Some(2),
        KnownFn::Filterv => Some(2),
        KnownFn::Some => Some(2),
        KnownFn::Every => Some(2),
        KnownFn::Into => Some(2),
        KnownFn::Into3 => Some(3),
        KnownFn::Range1 => Some(1),
        KnownFn::Range2 => Some(2),
        KnownFn::Range3 => Some(3),
        KnownFn::Take => Some(2),
        KnownFn::Drop => Some(2),
        KnownFn::Reverse => Some(1),
        KnownFn::Sort => Some(1),
        KnownFn::SortBy => Some(2),
        KnownFn::Keys => Some(1),
        KnownFn::Vals => Some(1),
        KnownFn::Update => Some(3),
        KnownFn::GetIn => Some(2),
        KnownFn::AssocIn => Some(3),
        KnownFn::IsNumber => Some(1),
        KnownFn::IsString => Some(1),
        KnownFn::IsKeyword => Some(1),
        KnownFn::IsSymbol => Some(1),
        KnownFn::IsBool => Some(1),
        KnownFn::IsInt => Some(1),
        KnownFn::Prn => Some(1),
        KnownFn::Print => Some(1),
        KnownFn::Atom => Some(1),
        KnownFn::GroupBy => Some(2),
        KnownFn::Frequencies => Some(1),
        KnownFn::Keep => Some(2),
        KnownFn::Remove => Some(2),
        KnownFn::MapIndexed => Some(2),
        KnownFn::Zipmap => Some(2),
        KnownFn::Complement => Some(1),
        KnownFn::Partition2 => Some(2),
        KnownFn::Partition3 => Some(3),
        KnownFn::Partition4 => Some(4),
        // Variadic: no fixed arity.
        _ => None,
    }
}
