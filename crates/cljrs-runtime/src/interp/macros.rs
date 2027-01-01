//! Macro expansion pipeline.

use crate::builtins::form::{expand_anon_fn, form_to_value, resolve_auto_forms};
use cljrs_reader::Form;
use cljrs_reader::form::FormKind;
use cljrs_types::span::Span;
use cljrs_value::{Symbol, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::env::dynamics;
use crate::env::env::Env;
use crate::env::error::{EvalError, EvalResult};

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
    macroexpand_all_with_bound(form, env, &[])
}

/// [`macroexpand_all`] for a function body, whose parameters and captured
/// locals (`bound`) are not in `env`'s frames.
pub fn macroexpand_all_with_bound(
    form: &Form,
    env: &mut Env,
    bound: &[Arc<str>],
) -> EvalResult<Form> {
    let mut shadowed: HashSet<String> = bound
        .iter()
        .filter(|name| name.ends_with('.'))
        .map(|name| name.to_string())
        .collect();
    collect_dotted_bindings(form, false, &mut shadowed);
    with_expansion_reads(|| macroexpand_all_inner(form, env, &shadowed))
}

// ── Qualified special forms ───────────────────────────────────────────────────

/// The special form `head` names through a namespace that resolves to
/// `clojure.core` (`core/let`, `clojure.core/fn`), shared by every tier.
///
/// A library that defines its own `let` excludes the core one and then binds
/// with `core/let`, as `clojure.test.check.generators` does.
pub fn qualified_special_form<'a>(head: &'a str, env: &Env) -> Option<&'a str> {
    let (ns, name) = head.split_once('/')?;
    (!ns.is_empty()
        && crate::interp::eval::is_special_form(name)
        && env.resolve_ns_part(ns).as_ref() == "clojure.core")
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
/// `shadowed` holds names bound by code the caller has not evaluated yet. With
/// `known_type_only`, `Name.` is rewritten only when `Name` already names a
/// type: expansion ahead of evaluation (IR, AOT) cannot see a `Name.` var that
/// will be defined later. The tree walker passes `false`, so that an unknown
/// type is reported as one.
pub fn rewrite_constructor(
    head: &Form,
    args: &[Form],
    env: &Env,
    shadowed: &HashSet<String>,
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
        args[0].kind = FormKind::Symbol(class_name_var(env, class)?);
        return Some((head.clone(), args));
    }

    let class = name.strip_suffix('.')?;
    if class.is_empty()
        || class.ends_with('.')
        || class.starts_with('.')
        || shadowed.contains(name)
        || env.lookup_local_frames(name).is_some()
        || lookup_symbol(env, name).is_some()
    {
        return None;
    }
    let resolved = class_name_var(env, class);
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
fn class_name_var(env: &Env, class: &str) -> Option<String> {
    if class.contains('/')
        || env.lookup_local_frames(class).is_some()
        || lookup_symbol(env, class).is_some()
    {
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

/// The expansion of the sugar at the head of `form`, if it has any: a
/// qualified special form or a constructor spelling.
fn expand_head(form: &Form, env: &Env, shadowed: &HashSet<String>) -> Option<Form> {
    let FormKind::List(parts) = &form.kind else {
        return None;
    };
    let (head, args) = parts.split_first()?;
    let special = head
        .as_symbol()
        .and_then(|s| qualified_special_form(s, env));
    let (head, args) = match special {
        Some(name) => (
            Form::new(FormKind::Symbol(name.to_string()), head.span.clone()),
            args.to_vec(),
        ),
        None => rewrite_constructor(head, args, env, shadowed, true)?,
    };
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(head);
    parts.extend(args);
    Some(Form::new(FormKind::List(parts), form.span.clone()))
}

/// Symbols ending in `.` that appear anywhere but at the head of a list: the
/// only ones `form` can bind as locals.
fn collect_dotted_bindings(form: &Form, is_head: bool, out: &mut HashSet<String>) {
    match &form.kind {
        FormKind::Symbol(s) if !is_head && s.len() > 1 && s.ends_with('.') => {
            out.insert(s.clone());
        }
        FormKind::List(items) => {
            for (i, item) in items.iter().enumerate() {
                collect_dotted_bindings(item, i == 0, out);
            }
        }
        FormKind::Vector(items) | FormKind::Map(items) | FormKind::Set(items) => {
            for item in items {
                collect_dotted_bindings(item, false, out);
            }
        }
        FormKind::Meta(_, inner) => collect_dotted_bindings(inner, false, out),
        _ => {}
    }
}

/// Expand a form one step.  Returns the same form if it is not a macro call.
fn macroexpand_1_inner(form: &Form, env: &mut Env) -> EvalResult<Form> {
    macroexpand_1_shadowed(form, env, &HashSet::new())
}

fn macroexpand_1_shadowed(
    form: &Form,
    env: &mut Env,
    shadowed: &HashSet<String>,
) -> EvalResult<Form> {
    // Only expand list forms whose head is a macro symbol.
    if let FormKind::List(parts) = &form.kind
        && let Some(FormKind::Symbol(s)) = parts.first().map(|f| &f.kind)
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
        return value_to_form(&expanded, dummy);
    }
    Ok(expand_head(form, env, shadowed).unwrap_or_else(|| form.clone()))
}

/// Fully expand a form until the head is no longer a macro.
fn macroexpand_inner(form: &Form, env: &mut Env) -> EvalResult<Form> {
    macroexpand_shadowed(form, env, &HashSet::new())
}

fn macroexpand_shadowed(
    form: &Form,
    env: &mut Env,
    shadowed: &HashSet<String>,
) -> EvalResult<Form> {
    let mut current = form.clone();
    loop {
        // `macroexpand_1` returns an unchanged clone for non-macro forms.  Do
        // not use structural equality to discover that case: IEEE NaN is not
        // equal to itself, so a form containing `##NaN` would otherwise make
        // this fixed-point loop run forever.
        let is_macro_call = matches!(
            &current.kind,
            FormKind::List(parts)
                if matches!(parts.first().map(|f| &f.kind), Some(FormKind::Symbol(s)) if resolve_macro(s, env).is_some())
        );
        if !is_macro_call && expand_head(&current, env, shadowed).is_none() {
            return Ok(current);
        }

        let expanded = macroexpand_1_shadowed(&current, env, shadowed)?;
        if expanded == current {
            return Ok(current);
        }
        current = expanded;
    }
}

/// Recursively macro-expand all forms in a tree.
///
/// First expands the top-level form, then walks into sub-forms.
/// Special forms like `quote` are not walked into.
fn macroexpand_all_inner(
    form: &Form,
    env: &mut Env,
    shadowed: &HashSet<String>,
) -> EvalResult<Form> {
    // First, expand the top level.
    let expanded = macroexpand_shadowed(form, env, shadowed)?;

    let span = expanded.span.clone();
    let kind = match &expanded.kind {
        // Reader anonymous functions must become fn* before IR/AOT lowering.
        // Recurse into the expansion so macros in its body are expanded too;
        // quote boundaries are preserved by the ordinary walk below.
        FormKind::AnonFn(body) => {
            return macroexpand_all_inner(&expand_anon_fn(body, span), env, shadowed);
        }
        FormKind::List(parts) if !parts.is_empty() => {
            // Check if the head is a special form that shouldn't be walked.
            let head_name = match &parts[0].kind {
                FormKind::Symbol(s) => Some(s.as_str()),
                _ => None,
            };
            match head_name {
                // quote: don't expand inside quoted forms
                Some("quote") => return Ok(expanded),
                // fn*: expand body forms but not the param vector
                Some("fn*") => {
                    let mut new_parts = vec![parts[0].clone()];
                    // fn* can have multiple arities: (fn* ([x] body) ([x y] body2))
                    // or single arity: (fn* [x] body)
                    if parts.len() > 1 {
                        if let FormKind::Vector(_) = &parts[1].kind {
                            // Single arity: (fn* [params] body...)
                            new_parts.push(parts[1].clone()); // params
                            for p in &parts[2..] {
                                new_parts.push(macroexpand_all_inner(p, env, shadowed)?);
                            }
                        } else {
                            // Multi-arity: (fn* ([params] body) ...)
                            for arity in &parts[1..] {
                                if let FormKind::List(arity_parts) = &arity.kind {
                                    let mut new_arity = Vec::new();
                                    if let Some(params) = arity_parts.first() {
                                        new_arity.push(params.clone()); // param vector
                                    }
                                    for p in arity_parts.iter().skip(1) {
                                        new_arity.push(macroexpand_all_inner(p, env, shadowed)?);
                                    }
                                    new_parts.push(Form::new(
                                        FormKind::List(new_arity),
                                        arity.span.clone(),
                                    ));
                                } else {
                                    // Name or other token before arities
                                    new_parts.push(arity.clone());
                                }
                            }
                        }
                    }
                    FormKind::List(new_parts)
                }
                // let*, loop*: expand bindings values and body, but not binding names
                Some("let*") | Some("loop*") => {
                    let mut new_parts = vec![parts[0].clone()];
                    if parts.len() > 1 {
                        // Expand binding values (every other form in the vector)
                        if let FormKind::Vector(bindings) = &parts[1].kind {
                            let mut new_bindings = Vec::new();
                            for (i, b) in bindings.iter().enumerate() {
                                if i % 2 == 0 {
                                    new_bindings.push(b.clone()); // binding name
                                } else {
                                    new_bindings.push(macroexpand_all_inner(b, env, shadowed)?);
                                }
                            }
                            new_parts.push(Form::new(
                                FormKind::Vector(new_bindings),
                                parts[1].span.clone(),
                            ));
                        } else {
                            new_parts.push(parts[1].clone());
                        }
                        for p in &parts[2..] {
                            new_parts.push(macroexpand_all_inner(p, env, shadowed)?);
                        }
                    }
                    FormKind::List(new_parts)
                }
                // catch/finally inside try: handled naturally by walking
                _ => {
                    // Generic: expand all sub-forms
                    let new_parts = parts
                        .iter()
                        .map(|p| macroexpand_all_inner(p, env, shadowed))
                        .collect::<EvalResult<Vec<_>>>()?;
                    FormKind::List(new_parts)
                }
            }
        }
        FormKind::Vector(items) => {
            let new_items = items
                .iter()
                .map(|i| macroexpand_all_inner(i, env, shadowed))
                .collect::<EvalResult<Vec<_>>>()?;
            FormKind::Vector(new_items)
        }
        FormKind::Map(items) => {
            let new_items = items
                .iter()
                .map(|i| macroexpand_all_inner(i, env, shadowed))
                .collect::<EvalResult<Vec<_>>>()?;
            FormKind::Map(new_items)
        }
        FormKind::Set(items) => {
            let new_items = items
                .iter()
                .map(|i| macroexpand_all_inner(i, env, shadowed))
                .collect::<EvalResult<Vec<_>>>()?;
            FormKind::Set(new_items)
        }
        // Reader dereference evaluates its operand, so nested macros must
        // expand before IR/AOT lowering just as in an explicit deref call.
        FormKind::Deref(inner) => {
            FormKind::Deref(Box::new(macroexpand_all_inner(inner, env, shadowed)?))
        }
        // Atoms, keywords, strings, etc. — no sub-forms.
        _ => return Ok(expanded),
    };
    Ok(Form::new(kind, span))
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
/// namespace: the tree walker dispatches special forms first, and the core
/// macros expand into bare `let`, `fn` and `loop`.
fn resolve_macro(sym: &str, env: &Env) -> Option<cljrs_value::CljxFn> {
    let parsed = Symbol::parse(sym);
    let ns: Arc<str> = if crate::interp::eval::is_special_form(sym) {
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
