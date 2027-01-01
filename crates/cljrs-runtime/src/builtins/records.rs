//! The `defrecord` constructor, `record?`, and `dissoc` on a record.
//!
//! Everything else that a record does as a map goes through
//! [`Value::as_map`] and [`TypeInstance::with_fields`].

use std::sync::Arc;

use crate::env::callback::capture_eval_context;
use cljrs_gc::GcPtr;
use cljrs_value::{DatatypeKind, TypeInstance, Value, ValueError, ValueResult};

/// The type tag that a string or a symbol names.
fn type_tag_of(v: &Value) -> ValueResult<Arc<str>> {
    match v {
        Value::Str(s) => Ok(Arc::from(s.get().as_str())),
        Value::Symbol(s) => Ok(Arc::from(s.get().name.as_ref())),
        v => Err(ValueError::WrongType {
            expected: "string or symbol",
            got: v.type_name().to_string(),
        }),
    }
}

/// `(make-record-instance type-tag fields-map)`: a `defrecord` instance.
pub fn make_record_instance(args: &[Value]) -> ValueResult<Value> {
    let fields = args[1]
        .as_map()
        .cloned()
        .ok_or_else(|| ValueError::WrongType {
            expected: "map",
            got: args[1].type_name().to_string(),
        })?;
    Ok(Value::TypeInstance(GcPtr::new(TypeInstance {
        type_tag: type_tag_of(&args[0])?,
        kind: DatatypeKind::Record,
        fields,
        mutable: None,
        methods: None,
    })))
}

/// `(record? x)`: true for a `defrecord` instance, with or without metadata.
pub fn record_q(args: &[Value]) -> ValueResult<Value> {
    Ok(Value::Bool(matches!(
        args[0].unwrap_meta(),
        Value::TypeInstance(ti) if ti.get().is_record()
    )))
}

/// `(dissoc record key ...)`.
///
/// A record always has the fields of its type. Without one of them it becomes
/// a plain map; without any other key it stays a record.
pub fn dissoc_record(record: &TypeInstance, keys: &[Value]) -> ValueResult<Value> {
    let declared =
        capture_eval_context().and_then(|(globals, _)| globals.type_fields(&record.type_tag));
    let is_declared = |key: &Value| match (key, &declared) {
        (Value::Keyword(k), Some((_, fields))) => {
            let k = k.get();
            k.namespace.is_none() && fields.iter().any(|(name, _)| *name == k.name)
        }
        // The type is not defined in this isolate, so its fields are unknown.
        (_, None) => true,
        _ => false,
    };
    let fields = keys
        .iter()
        .fold(record.fields.clone(), |fields, key| fields.dissoc(key));
    Ok(if keys.iter().any(is_declared) {
        Value::Map(fields)
    } else {
        Value::TypeInstance(GcPtr::new(record.with_fields(fields)?))
    })
}
