//! Protocol method impls written inline in `deftype`, `defrecord` and `reify`.
//!
//! These forms repeat the method name once per arity, so the bodies of one
//! method are collected first and then become the arities of one fn.

use std::borrow::Cow;
use std::sync::Arc;

use crate::env::env::Env;
use crate::env::error::{EvalError, EvalResult};
use crate::interp::special::{desugar_pre_post_conditions, parse_arity, synth_field_scope};
use cljrs_gc::GcPtr;
use cljrs_reader::Form;
use cljrs_reader::form::FormKind;
use cljrs_value::{CljxFn, CljxFnArity, Keyword, Protocol, Value};

/// One method of a datatype form, with every body written for it.
pub(super) struct MethodImpl<'a> {
    pub(super) protocol: GcPtr<Protocol>,
    pub(super) name: Arc<str>,
    /// Each `(method [params] body ...)` list, in source order.
    bodies: Vec<&'a [Form]>,
}

impl<'a> MethodImpl<'a> {
    /// Record a body of `protocol`'s method `name`, next to the bodies already
    /// written for it.
    pub(super) fn add_body(
        methods: &mut Vec<Self>,
        protocol: &GcPtr<Protocol>,
        name: Arc<str>,
        parts: &'a [Form],
    ) {
        let written = methods
            .iter_mut()
            .find(|m| m.name == name && GcPtr::ptr_eq(&m.protocol, protocol));
        match written {
            Some(method) => method.bodies.push(parts),
            None => methods.push(Self {
                protocol: protocol.clone(),
                name,
                bodies: vec![parts],
            }),
        }
    }

    /// Build the fn that implements this method, with one arity per body.
    pub(super) fn build_fn(
        &self,
        fields: &[Arc<str>],
        mutable_fields: &[Arc<str>],
        env: &mut Env,
    ) -> EvalResult<Value> {
        let mut arities: Vec<CljxFnArity> = Vec::with_capacity(self.bodies.len());
        for parts in &self.bodies {
            let arity = parse_impl_arity(parts, fields, mutable_fields)?;
            let same_arity = |a: &CljxFnArity| {
                a.params.len() == arity.params.len()
                    && a.rest_param.is_some() == arity.rest_param.is_some()
            };
            if arities.iter().any(same_arity) {
                return Err(EvalError::Runtime(format!(
                    "method {} has two bodies with the same arity",
                    self.name
                )));
            }
            arities.push(arity);
        }
        let (closed_over_names, closed_over_vals) = env.all_local_bindings();
        // An impl must not be a named fn. A name binds itself inside its own
        // body, so `(show [_] (show inner))` would call this impl again instead
        // of dispatching on `inner` through the protocol. The label is only for
        // error messages.
        let mut cljrs_fn = CljxFn::new(
            None,
            arities,
            closed_over_names,
            closed_over_vals,
            false,
            Arc::clone(&env.current_ns),
        );
        cljrs_fn.label = Some(self.name.clone());
        Ok(Value::Fn(GcPtr::new_isolated(cljrs_fn)))
    }
}

/// Parse one `(method [params] body ...)` list, with the type's fields in
/// scope in the body.
fn parse_impl_arity(
    parts: &[Form],
    fields: &[Arc<str>],
    mutable_fields: &[Arc<str>],
) -> EvalResult<CljxFnArity> {
    let [_name, params_form, body @ ..] = parts else {
        return Err(EvalError::Runtime(
            "protocol method impl requires params and body".into(),
        ));
    };
    if fields.is_empty() {
        return parse_arity(params_form, body);
    }
    let params_form = name_instance_param(params_form);
    // The field scope wraps the body, so a `:pre`/`:post` map has to be
    // expanded first: afterwards it is not the head of the body.
    let checked = desugar_pre_post_conditions(body);
    let scoped = synth_field_scope(&params_form, fields, mutable_fields, &checked);
    parse_arity(&params_form, scoped.as_deref().unwrap_or(body))
}

/// The name the instance param takes when a later param reuses its own.
const SHADOWED_INSTANCE: &str = "__impl_this__";

/// Give the instance param of `[_ _]` a name that still reaches the instance.
/// The source name stays bound to the later param, as in Clojure, but the
/// fields have to be read from the first one.
fn name_instance_param(params_form: &Form) -> Cow<'_, Form> {
    if let Some([instance, others @ ..]) = params_form.as_vector()
        && let Some(name) = instance.as_symbol()
        && others.iter().any(|p| binds(p, name))
    {
        let span = instance.span.clone();
        let mut params = vec![Form::new(FormKind::Symbol(SHADOWED_INSTANCE.into()), span)];
        params.extend_from_slice(others);
        return Cow::Owned(Form::new(
            FormKind::Vector(params),
            params_form.span.clone(),
        ));
    }
    Cow::Borrowed(params_form)
}

/// Whether the binding form `pattern` binds `name`, at any depth.
pub(super) fn binds(pattern: &Form, name: &str) -> bool {
    match &pattern.kind {
        FormKind::Symbol(s) => s == name,
        FormKind::Meta(_, inner) => binds(inner, name),
        FormKind::Vector(items) => items.iter().any(|p| binds(p, name)),
        FormKind::Map(entries) => entries.as_chunks::<2>().0.iter().any(|[key, value]| {
            let FormKind::Keyword(directive) = &key.kind else {
                return binds(key, name);
            };
            match Keyword::parse(directive).name.as_ref() {
                "as" => binds(value, name),
                // `{:keys [a/b]}` binds `b`.
                "keys" | "strs" | "syms" => value.as_vector().is_some_and(|keys| {
                    keys.iter().any(|key| match &key.kind {
                        FormKind::Symbol(k) | FormKind::Keyword(k) | FormKind::AutoKeyword(k) => {
                            Keyword::parse(k).name.as_ref() == name
                        }
                        _ => false,
                    })
                }),
                // `:or` names locals bound elsewhere in the pattern.
                _ => false,
            }
        }),
        _ => false,
    }
}
