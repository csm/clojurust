//! Macro expansion pipeline.

use crate::builtins::form::{
    expand_anon_fn, expand_reader_conds_cow, form_to_value, resolve_auto_forms,
};
use crate::builtins::special::CLOJURE_SPECIAL_SYMBOLS;
use cljrs_reader::Form;
use cljrs_reader::form::FormKind;
use cljrs_types::span::Span;
use cljrs_value::{Symbol, Value};
use std::collections::HashMap;
use std::sync::Arc;

use crate::env::dynamics;
use crate::env::env::Env;
use crate::env::error::{EvalError, EvalResult};
use crate::interp::destructure::bind_names;
use crate::interp::eval::is_special_form;

fn with_expansion_reads(body: impl FnOnce() -> EvalResult<Form>) -> EvalResult<Form> {
    #[cfg(feature = "no-gc")]
    let scratch = if !cljrs_gc::region::ReadScope::is_active()
        && !cljrs_gc::alloc_ctx::invocation_is_active()
    {
        Some(cljrs_gc::alloc_ctx::ScratchGuard::new())
    } else {
        None
    };
    let result = body();
    #[cfg(feature = "no-gc")]
    if let Some(mut scratch) = scratch {
        scratch.pop_for_return();
        return match result {
            Ok(form) => Ok(form),
            Err(error) => match crate::interp::eval::publish_result(Err(error), None) {
                Err(error) => Err(error),
                Ok(_) => unreachable!(),
            },
        };
    }
    result
}

/// Expand a form once, owning borrowed values until the returned form is built.
pub fn macroexpand_1(form: &Form, env: &mut Env) -> EvalResult<Form> {
    with_expansion_reads(|| macroexpand_1_inner(form, env))
}
/// Expand the head to a fixed point within a scoped ownership boundary.
pub fn macroexpand(form: &Form, env: &mut Env) -> EvalResult<Form> {
    with_expansion_reads(|| macroexpand_inner(form, env))
}
/// Expand every eligible subform within a scoped ownership boundary.
pub fn macroexpand_all(form: &Form, env: &mut Env) -> EvalResult<Form> {
    with_expansion_reads(|| macroexpand_all_inner(form, env, &mut Locals::in_frames()))
}

/// [`macroexpand_all`] for a function body, given the locals it starts with.
/// `env`'s frames are those of a caller, and hide nothing in the body.
pub fn macroexpand_all_with_bound(
    form: &Form,
    env: &mut Env,
    bound: &[Arc<str>],
) -> EvalResult<Form> {
    let mut locals = Locals {
        names: bound.to_vec(),
        in_frames: false,
    };
    with_expansion_reads(|| macroexpand_all_inner(form, env, &mut locals))
}

// ── Locals ───────────────────────────────────────────────────────────────────

/// The locals in scope where a form is expanded. A local hides the macro, or
/// the special form that is a macro in Clojure, of the same name.
pub struct Locals {
    /// Bound by code that is expanded but not evaluated yet.
    names: Vec<Arc<str>>,
    /// Whether the locals in the frames of the [`Env`] are in scope as well.
    in_frames: bool,
}

impl Locals {
    /// The locals in the frames of the [`Env`], and no others.
    pub const fn in_frames() -> Self {
        Self {
            names: Vec::new(),
            in_frames: true,
        }
    }

    fn contains(&self, name: &str, env: &Env) -> bool {
        self.names.iter().any(|n| n.as_ref() == name) || (self.in_frames && env.has_local(name))
    }

    /// Whether a list with the head `name` is a call of a local.
    fn hide(&self, name: &str, env: &Env) -> bool {
        !CLOJURE_SPECIAL_SYMBOLS.contains(&name) && self.contains(name, env)
    }

    fn bind(&mut self, pattern: &Form) {
        bind_names(pattern, &mut self.names);
    }
}

/// The local that `head` names, if [`macroexpand`] wrote it as `(do name)`:
/// the call `(fn 1)` of a local `fn` expands to `((do fn) 1)`, which nothing
/// takes for the special form.
pub fn hidden_callee(head: &Form) -> Option<&Form> {
    match head.as_list()? {
        [d, name]
            if d.as_symbol() == Some("do") && name.as_symbol().is_some_and(is_special_form) =>
        {
            Some(name)
        }
        _ => None,
    }
}

// ── Qualified special forms ───────────────────────────────────────────────────

/// The special form `head` names through a namespace that resolves to
/// `clojure.core` (`core/let`, `clojure.core/fn`), shared by every tier.
///
/// Syntax-quote and the core macros write them this way. So does a library
/// that defines its own `let`: it excludes the core one and then binds with
/// `core/let`, as `clojure.test.check.generators` does.
pub fn qualified_special_form<'a>(head: &'a str, env: &Env) -> Option<&'a str> {
    let (ns, name) = head.split_once('/')?;
    (!ns.is_empty()
        && is_special_form(name)
        && (ns == "clojure.core" || env.resolve_ns_part(ns).as_ref() == "clojure.core"))
        .then_some(name)
}

// ── Constructor sugar ─────────────────────────────────────────────────────────

/// Rewrite the constructor spellings of a call, shared by every tier:
///
/// - `(Name. args…)` becomes `(clojure.core/new Name args…)`, unless `Name.`
///   is itself a local or a var;
/// - a class-style type name, `my.ns.Name`, in either spelling becomes the
///   symbol `my.ns/Name` that resolves to the type.
///
/// With `known_type_only`, `Name.` is rewritten only when `Name` already names a
/// type: expansion ahead of evaluation (IR, AOT) cannot see a `Name.` var that
/// will be defined later. The tree walker passes `false`, so that an unknown
/// type is reported as one.
pub fn rewrite_constructor(
    head: &Form,
    args: &[Form],
    env: &Env,
    locals: &Locals,
    known_type_only: bool,
) -> Option<(Form, Vec<Form>)> {
    let FormKind::Symbol(name) = &head.kind else {
        return None;
    };
    if name == "new" || name == "clojure.core/new" {
        let first = args.first()?;
        let FormKind::Symbol(class) = &first.kind else {
            return None;
        };
        let mut args = args.to_vec();
        args[0].kind = FormKind::Symbol(class_name_var(env, locals, class)?);
        return Some((head.clone(), args));
    }

    let class = name.strip_suffix('.')?;
    if class.is_empty()
        || class.ends_with('.')
        || class.starts_with('.')
        || locals.contains(name, env)
        || lookup_symbol(env, name).is_some()
    {
        return None;
    }
    let resolved = class_name_var(env, locals, class);
    if known_type_only
        && resolved.is_none()
        && !crate::interp::eval::is_jvm_class_name(class)
        && !matches!(lookup_symbol(env, class), Some(Value::Symbol(_)))
    {
        return None;
    }
    let mut new_args = Vec::with_capacity(args.len() + 1);
    new_args.push(Form::new(
        FormKind::Symbol(resolved.unwrap_or_else(|| class.to_string())),
        head.span.clone(),
    ));
    new_args.extend_from_slice(args);
    let new_head = Form::new(
        FormKind::Symbol("clojure.core/new".to_string()),
        head.span.clone(),
    );
    Some((new_head, new_args))
}

fn lookup_symbol(env: &Env, sym: &str) -> Option<Value> {
    let parsed = Symbol::parse(sym);
    let ns = env.resolve_ns_or_current(parsed.namespace.as_deref());
    env.globals.lookup_in_ns(&ns, parsed.name.as_ref())
}

/// `my.ns/Name` for a class-style type name `my.ns.Name` (with `_` also read
/// as `-`, the JVM's package spelling) that does not resolve as written.
fn class_name_var(env: &Env, locals: &Locals, class: &str) -> Option<String> {
    if class.contains('/') || locals.contains(class, env) || lookup_symbol(env, class).is_some() {
        return None;
    }
    let (pkg, name) = class.rsplit_once('.')?;
    [pkg.to_string(), pkg.replace('_', "-")]
        .into_iter()
        .find(|ns| {
            let tag = format!("{ns}.{name}");
            matches!(
                env.globals.lookup_in_ns(ns, name),
                Some(Value::Symbol(s)) if s.get().full_name() == tag
            )
        })
        .map(|ns| format!("{ns}/{name}"))
}

/// What one step of expansion makes of a form.
enum Step {
    /// There is nothing to expand at the head.
    Done,
    /// The head of the new form may expand further.
    Expanded(Form),
    /// The head of the new form is settled: `let` is the special form there,
    /// even where a local is called `let`.
    Settled(Form),
}

/// The step for a list that is no macro call: a call of a local, a qualified
/// special form or a constructor spelling.
fn expand_head(form: &Form, env: &Env, locals: &Locals) -> Step {
    let FormKind::List(parts) = &form.kind else {
        return Step::Done;
    };
    let Some((head, args)) = parts.split_first() else {
        return Step::Done;
    };
    let list = |head: Form, args: &[Form]| {
        let mut parts = Vec::with_capacity(args.len() + 1);
        parts.push(head);
        parts.extend_from_slice(args);
        Form::new(FormKind::List(parts), form.span.clone())
    };
    let symbol = |name: &str| Form::new(FormKind::Symbol(name.to_string()), head.span.clone());
    if let Some(name) = head.as_symbol() {
        if locals.hide(name, env) {
            if !is_special_form(name) {
                return Step::Done;
            }
            // See `hidden_callee`.
            let callee = FormKind::List(vec![symbol("do"), symbol(name)]);
            return Step::Settled(list(Form::new(callee, head.span.clone()), args));
        }
        if let Some(name) = qualified_special_form(name, env) {
            return Step::Settled(list(symbol(name), args));
        }
    }
    match rewrite_constructor(head, args, env, locals, true) {
        Some((head, args)) => Step::Expanded(list(head, &args)),
        None => Step::Done,
    }
}

/// Expand a form one step.  Returns the same form if it is not a macro call.
fn macroexpand_1_inner(form: &Form, env: &mut Env) -> EvalResult<Form> {
    Ok(match expand_step(form, env, &Locals::in_frames())? {
        Step::Done => form.clone(),
        Step::Expanded(form) | Step::Settled(form) => form,
    })
}

fn expand_step(form: &Form, env: &mut Env, locals: &Locals) -> EvalResult<Step> {
    // Only expand list forms whose head is a macro symbol.
    if let FormKind::List(parts) = &form.kind
        && let Some(FormKind::Symbol(s)) = parts.first().map(|f| &f.kind)
        && !locals.hide(s, env)
        && let Some(macro_fn) = resolve_macro(s, env)
    {
        // Resolve ::keywords using the caller's namespace before the macro sees
        // them.  In Clojure, ::kw is resolved at READ time; since cljrs keeps
        // AutoKeyword forms in the AST until eval, we resolve them here — the
        // last point at which env.current_ns reflects the call site.
        let resolved = resolve_auto_forms(form, env)?;
        let parts = if let FormKind::List(p) = &resolved.kind {
            p
        } else {
            unreachable!()
        };

        // Build &env value (local bindings as a map — empty at top level).
        let env_val = {
            let (names, vals) = env.all_local_bindings();
            let mut m = cljrs_value::MapValue::empty();
            for (name, val) in names.iter().zip(vals.iter()) {
                m = m.assoc(Value::symbol(Symbol::simple(name.as_ref())), val.clone());
            }
            Value::Map(m)
        };

        // `&form` is the whole call as a list and the macro's arguments are
        // that same list's tail, so convert each part once and share the
        // values between the two rather than converting every argument
        // subtree a second time. A macro body is often the largest thing in
        // the call, and `macroexpand` runs this to a fixed point.
        //
        // A `#?@` splice among the parts is the one case where the two
        // sequences genuinely differ: spliced into the list it contributes
        // its elements to the enclosing sequence, while in an argument
        // position it has no siblings and `form_to_value` rejects it. That
        // case keeps the original two-pass conversion.
        let spliced = parts
            .iter()
            .any(|f| matches!(f.kind, FormKind::ReaderCond { .. }));
        let (form_val, arg_vals) = if spliced {
            let mut arg_vals = Vec::with_capacity(parts.len() - 1);
            for p in &parts[1..] {
                arg_vals.push(form_to_value(p)?);
            }
            (form_to_value(&resolved)?, arg_vals)
        } else {
            let mut vals = Vec::with_capacity(parts.len());
            for p in parts.iter() {
                vals.push(form_to_value(p)?);
            }
            let form_val = crate::builtins::form::values_to_list(vals.iter().cloned());
            let arg_vals = vals.split_off(1);
            (form_val, arg_vals)
        };

        let mut args = Vec::with_capacity(arg_vals.len() + 2);
        args.push(form_val);
        args.push(env_val);
        args.extend(arg_vals);
        let expanded = {
            let _ns = bind_use_site_ns(env);
            crate::interp::apply::call_cljrs_fn(&macro_fn, &args, env)?
        };
        let dummy = Span::new(Arc::new("<macro>".to_string()), 0, 0, 1, 1);
        return value_to_form(&expanded, dummy).map(Step::Expanded);
    }
    Ok(expand_head(form, env, locals))
}

/// Fully expand a form until the head is no longer a macro.
fn macroexpand_inner(form: &Form, env: &mut Env) -> EvalResult<Form> {
    macroexpand_in(form, env, &Locals::in_frames())
}

fn macroexpand_in(form: &Form, env: &mut Env, locals: &Locals) -> EvalResult<Form> {
    let mut current = form.clone();
    loop {
        // Structural equality cannot tell that nothing is left to expand:
        // IEEE NaN is not equal to itself, so a form containing `##NaN` would
        // make this fixed-point loop run forever.  `Step::Done` does.
        match expand_step(&current, env, locals)? {
            Step::Done => return Ok(current),
            Step::Settled(form) => return Ok(form),
            Step::Expanded(form) if form == current => return Ok(current),
            Step::Expanded(form) => current = form,
        }
    }
}

/// Recursively macro-expand all forms in a tree.
///
/// First expands the top-level form, then walks into sub-forms.
/// Special forms like `quote` are not walked into.  `locals` is left as it was.
fn macroexpand_all_inner(form: &Form, env: &mut Env, locals: &mut Locals) -> EvalResult<Form> {
    // First, expand the top level.
    let expanded = macroexpand_in(form, env, locals)?;

    let span = expanded.span.clone();
    let kind = match &expanded.kind {
        // Reader anonymous functions must become fn* before IR/AOT lowering.
        // Recurse into the expansion so macros in its body are expanded too;
        // quote boundaries are preserved by the ordinary walk below.
        FormKind::AnonFn(body) => {
            return macroexpand_all_inner(&expand_anon_fn(body, span), env, locals);
        }
        FormKind::List(parts) if !parts.is_empty() => {
            let depth = locals.names.len();
            let new_parts = match parts[0].as_symbol() {
                // quote: don't expand inside quoted forms
                Some("quote") => return Ok(expanded),
                Some("fn" | "fn*" | "defn" | "defn-" | "defmacro") => {
                    expand_fn(parts, env, locals)?
                }
                Some("let" | "let*" | "loop" | "loop*") => expand_let(parts, env, locals)?,
                Some("letfn") => expand_letfn(parts, env, locals)?,
                Some("catch") => {
                    if let Some(name) = parts.get(2) {
                        locals.bind(name);
                    }
                    expand_each(parts, env, locals)?
                }
                _ => expand_each(parts, env, locals)?,
            };
            locals.names.truncate(depth);
            FormKind::List(new_parts)
        }
        FormKind::Vector(items) => FormKind::Vector(expand_each(items, env, locals)?),
        FormKind::Map(items) => FormKind::Map(expand_each(items, env, locals)?),
        FormKind::Set(items) => FormKind::Set(expand_each(items, env, locals)?),
        // Reader dereference evaluates its operand, so nested macros must
        // expand before IR/AOT lowering just as in an explicit deref call.
        FormKind::Deref(inner) => {
            FormKind::Deref(Box::new(macroexpand_all_inner(inner, env, locals)?))
        }
        FormKind::Meta(meta, inner) => {
            let value = macroexpand_all_inner(inner, env, locals)?;
            let meta = if inner.takes_runtime_meta() {
                macroexpand_all_inner(meta, env, locals)?
            } else if value.takes_runtime_meta() {
                // A hint on a macro call is none on what the call expands to.
                return Ok(value);
            } else {
                meta.as_ref().clone()
            };
            FormKind::Meta(Box::new(meta), Box::new(value))
        }
        // Atoms, keywords, strings, etc. — no sub-forms.
        _ => return Ok(expanded),
    };
    Ok(Form::new(kind, span))
}

fn expand_each(forms: &[Form], env: &mut Env, locals: &mut Locals) -> EvalResult<Vec<Form>> {
    forms
        .iter()
        .map(|form| macroexpand_all_inner(form, env, locals))
        .collect()
}

/// `(head name? … [params] body…)` or `(head name? … ([params] body…)…)`,
/// which is `fn`, `defn` and the like, and also a function of `letfn`. The name
/// stays in `locals`.
fn expand_fn(parts: &[Form], env: &mut Env, locals: &mut Locals) -> EvalResult<Vec<Form>> {
    let mut out = vec![parts[0].clone()];
    for (i, part) in parts.iter().enumerate().skip(1) {
        if part.as_vector().is_some() {
            out.extend(expand_arity(&parts[i..], env, locals)?);
            break;
        }
        if let FormKind::List(arity) = &part.kind {
            let arity = expand_arity(arity, env, locals)?;
            out.push(Form::new(FormKind::List(arity), part.span.clone()));
            continue;
        }
        if part.as_symbol().is_some() {
            locals.bind(part);
        }
        out.push(macroexpand_all_inner(part, env, locals)?);
    }
    Ok(out)
}

/// `[params] body…`
fn expand_arity(parts: &[Form], env: &mut Env, locals: &mut Locals) -> EvalResult<Vec<Form>> {
    let Some((params, body)) = parts.split_first() else {
        return Ok(Vec::new());
    };
    let depth = locals.names.len();
    let mut out = vec![macroexpand_all_inner(params, env, locals)?];
    locals.bind(params);
    out.extend(expand_each(body, env, locals)?);
    locals.names.truncate(depth);
    Ok(out)
}

/// `(let [pattern init …] body…)` or a `loop`. An initializer sees the bindings
/// before it. The names stay in `locals`.
fn expand_let(parts: &[Form], env: &mut Env, locals: &mut Locals) -> EvalResult<Vec<Form>> {
    let Some(bindings) = parts.get(1).and_then(Form::as_vector) else {
        return expand_each(parts, env, locals);
    };
    let mut pairs = Vec::with_capacity(bindings.len());
    for pair in expand_reader_conds_cow(bindings).chunks(2) {
        pairs.extend(expand_each(pair, env, locals)?);
        locals.bind(&pair[0]);
    }
    let pairs = Form::new(FormKind::Vector(pairs), parts[1].span.clone());
    let mut out = vec![parts[0].clone(), pairs];
    out.extend(expand_each(&parts[2..], env, locals)?);
    Ok(out)
}

/// `(letfn [(name [params] body…) …] body…)`. Every function sees all names,
/// which stay in `locals`.
fn expand_letfn(parts: &[Form], env: &mut Env, locals: &mut Locals) -> EvalResult<Vec<Form>> {
    let Some(fns) = parts.get(1).and_then(Form::as_vector) else {
        return expand_each(parts, env, locals);
    };
    for name in fns.iter().filter_map(|f| f.as_list()?.first()) {
        locals.bind(name);
    }
    let mut expanded = Vec::with_capacity(fns.len());
    for f in fns {
        expanded.push(match &f.kind {
            FormKind::List(parts) if !parts.is_empty() => {
                let parts = expand_fn(parts, env, locals)?;
                Form::new(FormKind::List(parts), f.span.clone())
            }
            _ => f.clone(),
        });
    }
    let fns = Form::new(FormKind::Vector(expanded), parts[1].span.clone());
    let mut out = vec![parts[0].clone(), fns];
    out.extend(expand_each(&parts[2..], env, locals)?);
    Ok(out)
}

/// Binds `*ns*` to the namespace of the code being expanded, for as long as the
/// returned guard lives.
///
/// The two differ when a function body is expanded while its caller's
/// namespace is current. A macro that resolves symbols must see the namespace
/// the call is written in, as at compile time on the JVM. This holds even when
/// `*ns*` is thread-bound, by an outer expansion or by a `binding` around the
/// call of the enclosing function: the expansion is cached, so it must not
/// depend on who ran it first. `eval` under a `binding` is unaffected, since it
/// takes `env.current_ns` from `*ns*`.
pub(crate) fn bind_use_site_ns(env: &Env) -> Option<dynamics::BindingGuard> {
    let var = env.globals.lookup_var("clojure.core", "*ns*")?;
    match dynamics::deref_var(&var) {
        Some(Value::Namespace(ns)) if ns.get().name != env.current_ns => {}
        _ => return None,
    }
    let ns = env.globals.get_or_create_ns(&env.current_ns);
    Some(dynamics::push_frame(HashMap::from([(
        dynamics::var_key_of(&var),
        Value::Namespace(ns),
    )])))
}

/// If `sym` resolves to a macro in the current env, return its CljxFn.
///
/// The bare name of a special form never names a macro of the current
/// namespace: the tree walker dispatches special forms first.
fn resolve_macro(sym: &str, env: &Env) -> Option<cljrs_value::CljxFn> {
    let parsed = Symbol::parse(sym);
    let ns: Arc<str> = if is_special_form(sym) {
        Arc::from("clojure.core")
    } else {
        env.resolve_ns_or_current(parsed.namespace.as_deref())
    };
    let name = parsed.name.as_ref();

    let v = env.globals.lookup_in_ns(&ns, name)?;
    if let Value::Macro(f) = v {
        Some(f.get().clone())
    } else {
        None
    }
}

/// Convert a `Value` to a `Form` (inverse of `form_to_value`).
///
/// Used to convert a macro's output back to a Form for further evaluation.
pub fn value_to_form(val: &Value, span: Span) -> EvalResult<Form> {
    let kind = match val {
        Value::Nil => FormKind::Nil,
        Value::Bool(b) => FormKind::Bool(*b),
        Value::Long(n) => FormKind::Int(*n),
        Value::Double(f) => FormKind::Float(*f),
        Value::Str(s) => FormKind::Str(s.get().clone()),
        Value::Char(c) => FormKind::Char(*c),
        Value::BigInt(b) => FormKind::BigInt(b.get().to_string()),
        Value::BigDecimal(d) => FormKind::BigDecimal(d.get().to_string()),
        Value::Ratio(r) => FormKind::Ratio(format!("{}/{}", r.get().numer(), r.get().denom())),

        Value::Symbol(s) => FormKind::Symbol(s.get().full_name()),
        Value::Keyword(k) => FormKind::Keyword(k.get().full_name()),

        Value::List(l) => {
            let items = l.get();
            // Reconstruct reader special forms that were encoded as lists by form_to_value.
            let head_sym = items.iter().next().and_then(|v| {
                if let Value::Symbol(s) = v {
                    Some(s.get().name.clone())
                } else {
                    None
                }
            });
            match (head_sym.as_deref(), items.count()) {
                (Some("syntax-quote"), 2) => {
                    let inner = value_to_form(items.iter().nth(1).unwrap(), span.clone())?;
                    FormKind::SyntaxQuote(Box::new(inner))
                }
                (Some("unquote"), 2) => {
                    let inner = value_to_form(items.iter().nth(1).unwrap(), span.clone())?;
                    FormKind::Unquote(Box::new(inner))
                }
                (Some("unquote-splicing"), 2) => {
                    let inner = value_to_form(items.iter().nth(1).unwrap(), span.clone())?;
                    FormKind::UnquoteSplice(Box::new(inner))
                }
                _ => {
                    let forms: Vec<Form> = items
                        .iter()
                        .map(|v| value_to_form(v, span.clone()))
                        .collect::<EvalResult<_>>()?;
                    FormKind::List(forms)
                }
            }
        }
        Value::Vector(v) => {
            let forms: Vec<Form> = v
                .get()
                .iter()
                .map(|v| value_to_form(v, span.clone()))
                .collect::<EvalResult<_>>()?;
            FormKind::Vector(forms)
        }
        Value::Map(m) => {
            let mut forms = Vec::new();
            let mut err: Option<EvalError> = None;
            let sc = span.clone();
            m.for_each(|k, v| {
                if err.is_none() {
                    match (value_to_form(k, sc.clone()), value_to_form(v, sc.clone())) {
                        (Ok(kf), Ok(vf)) => {
                            forms.push(kf);
                            forms.push(vf);
                        }
                        (Err(e), _) | (_, Err(e)) => err = Some(e),
                    }
                }
            });
            if let Some(e) = err {
                return Err(e);
            }
            FormKind::Map(forms)
        }
        Value::Set(s) => {
            let forms: Vec<Form> = s
                .iter()
                .map(|v| value_to_form(v, span.clone()))
                .collect::<EvalResult<_>>()?;
            FormKind::Set(forms)
        }

        // Lazy sequences and cons cells: materialize into a list form.
        // This handles macro output like (cons 'do (map ...)).
        Value::LazySeq(ls) => {
            return value_to_form(
                &ls.get()
                    .try_realize()
                    .map_err(crate::env::error::realize_error_to_eval_error)?,
                span,
            );
        }
        Value::Cons(_) | Value::ChunkedCons(_) => {
            let mut items: Vec<Form> = Vec::new();
            let mut cur = val.clone();
            loop {
                match cur {
                    Value::Cons(cell) => {
                        items.push(value_to_form(&cell.get().head, span.clone())?);
                        cur = cell.get().tail.clone();
                    }
                    Value::ChunkedCons(cell) => {
                        for v in cell.get().chunk() {
                            items.push(value_to_form(v, span.clone())?);
                        }
                        cur = cell.get().rest().clone();
                    }
                    Value::LazySeq(ls) => {
                        cur = ls
                            .get()
                            .try_realize()
                            .map_err(crate::env::error::realize_error_to_eval_error)?
                    }
                    Value::List(l) => {
                        for v in l.get().iter() {
                            items.push(value_to_form(v, span.clone())?);
                        }
                        break;
                    }
                    Value::Nil => break,
                    _ => break,
                }
            }
            FormKind::List(items)
        }

        Value::Uuid(u) => {
            let uuid_str = uuid::Uuid::from_u128(u.get().0).to_string();
            FormKind::TaggedLiteral(
                "uuid".to_string(),
                Box::new(Form::new(FormKind::Str(uuid_str), span.clone())),
            )
        }

        // WithMeta: keep the annotation as a `^meta` wrapper so metadata a
        // macro received (or attached) survives back into the AST.
        //
        // The annotation is *quoted*: it is already a value, and re-analysing
        // it would resolve its contents as code — `{:tag 'String}` would look
        // up `String`, and `{:arglists '([x])}` would look up `x`.
        Value::WithMeta(inner, meta) => {
            if matches!(**meta, Value::Nil) {
                return value_to_form(inner, span);
            }
            let inner_form = value_to_form(inner, span.clone())?;
            let meta_form = value_to_form(meta, span.clone())?;
            let quoted_meta = Form::new(FormKind::Quote(Box::new(meta_form)), span.clone());
            FormKind::Meta(Box::new(quoted_meta), Box::new(inner_form))
        }

        Value::Pattern(p) => FormKind::Regex(p.get().as_str().to_string()),

        // Non-data types: wrap in a symbol placeholder (best effort).
        other => FormKind::Symbol(format!("#<{}>", other.type_name())),
    };
    Ok(Form::new(kind, span))
}
