//! Protocol method impls written inline in `deftype`, `defrecord` and `reify`.
//!
//! These forms repeat the method name once per arity, so the bodies of one
//! method are collected first and then become the arities of one fn.

use std::sync::Arc;

use crate::env::env::Env;
use crate::env::error::{EvalError, EvalResult};
use crate::interp::special::{parse_arity, synth_field_scope};
use cljrs_gc::GcPtr;
use cljrs_reader::Form;
use cljrs_value::{CljxFn, CljxFnArity, Protocol, Value};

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
        // of dispatching on `inner` through the protocol.
        let cljrs_fn = CljxFn::new(
            None,
            arities,
            closed_over_names,
            closed_over_vals,
            false,
            Arc::clone(&env.current_ns),
        );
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
    let scoped = if fields.is_empty() {
        None
    } else {
        synth_field_scope(params_form, fields, mutable_fields, body)
    };
    parse_arity(params_form, scoped.as_deref().unwrap_or(body))
}
