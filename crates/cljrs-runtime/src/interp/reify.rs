//! `(deftype* Name :reify Proto (method [this] body ...) ...)`, the form that
//! the `reify` macro expands to.

use std::sync::Arc;

use crate::env::env::Env;
use crate::env::error::EvalResult;
use crate::interp::special::parse_method_impls;
use cljrs_gc::GcPtr;
use cljrs_reader::Form;
use cljrs_value::{DatatypeKind, InstanceMethod, InstanceMethods, MapValue, TypeInstance, Value};

/// Make an instance whose methods close over the locals in scope here.
///
/// The methods stay on the instance. Registering them under `type_tag` would
/// give the fns of the latest evaluation to every earlier instance, and would
/// drop every protocol inline cache each time the form runs. The protocol keeps
/// only the tag, for `extends?`.
pub(super) fn eval_reify(type_tag: Arc<str>, impls: &[Form], env: &mut Env) -> EvalResult {
    let mut methods = Vec::new();
    for method in parse_method_impls(impls, env)? {
        method.protocol.get().add_reify_tag(&type_tag);
        methods.push(InstanceMethod {
            function: method.build_fn(&[], &[], env)?,
            protocol: method.protocol,
            name: method.name,
        });
    }
    Ok(Value::TypeInstance(GcPtr::new(TypeInstance {
        type_tag,
        kind: DatatypeKind::Reify,
        fields: MapValue::empty(),
        mutable: None,
        methods: Some(InstanceMethods::new(methods)),
    })))
}
