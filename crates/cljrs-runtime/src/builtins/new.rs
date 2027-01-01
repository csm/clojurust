use std::sync::Arc;

use crate::env::callback::capture_eval_context;
use cljrs_gc::GcPtr;
use cljrs_value::error::ExceptionInfo;
use cljrs_value::{Atom, Keyword, MapValue, TypeInstance, Value, ValueError, ValueResult};

// Work-alike for 'new' for a limited set of "classes"
pub fn builtin_new(args: &[Value]) -> ValueResult<Value> {
    if let Value::Symbol(symbol) = &args[0] {
        match symbol.get().full_name().as_str() {
            "Exception" | "java.lang.Exception" => builtin_exception_dot(&args[1..]),
            name => construct_type(name, &args[1..]),
        }
    } else {
        Err(ValueError::WrongType {
            expected: "symbol",
            got: args[0].type_name().to_string(),
        })
    }
}

/// Construct a `defrecord` or `deftype` instance from its type tag.
fn construct_type(tag: &str, args: &[Value]) -> ValueResult<Value> {
    let (kind, fields) = capture_eval_context()
        .and_then(|(globals, _)| globals.type_fields(tag))
        .ok_or_else(|| ValueError::Other(format!("unknown type {tag}")))?;
    if args.len() != fields.len() {
        return Err(ValueError::ArityError {
            name: format!("{tag}."),
            expected: fields.len().to_string(),
            got: args.len(),
        });
    }
    let mut immutable = MapValue::empty();
    let mut mutable = MapValue::empty();
    for ((name, is_mutable), arg) in fields.iter().zip(args) {
        let key = Value::keyword(Keyword::simple(name.as_ref()));
        let map = if *is_mutable {
            &mut mutable
        } else {
            &mut immutable
        };
        *map = map.assoc(key, arg.clone());
    }
    let mutable = fields
        .iter()
        .any(|(_, m)| *m)
        .then(|| GcPtr::new_isolated(Atom::new(Value::Map(mutable))));
    Ok(Value::TypeInstance(GcPtr::new(TypeInstance {
        type_tag: Arc::from(tag),
        kind,
        fields: immutable,
        mutable,
        methods: None,
    })))
}

pub fn builtin_exception_dot(args: &[Value]) -> ValueResult<Value> {
    if args.is_empty() {
        Ok(Value::Error(GcPtr::new(ExceptionInfo::new(
            ValueError::Other("".to_string()),
            "".to_string(),
            None,
            None,
        ))))
    } else if args.len() == 1 {
        match &args[0] {
            Value::Str(s) => Ok(Value::Error(GcPtr::new(ExceptionInfo::new(
                ValueError::Other(s.get().to_string()),
                s.get().to_string(),
                None,
                None,
            )))),
            Value::Error(e) => Ok(Value::Error(GcPtr::new(ExceptionInfo::new(
                ValueError::Other("".to_string()),
                "".to_string(),
                None,
                Some(e.clone()),
            )))),
            v => Err(ValueError::WrongType {
                expected: "str or error",
                got: v.type_name().to_string(),
            }),
        }
    } else {
        let message = match &args[0] {
            Value::Str(s) => s.get().to_string(),
            v => {
                return Err(ValueError::WrongType {
                    expected: "str",
                    got: v.type_name().to_string(),
                });
            }
        };
        let cause = match &args[1] {
            Value::Error(e) => Some(e.clone()),
            v => {
                return Err(ValueError::WrongType {
                    expected: "error",
                    got: v.type_name().to_string(),
                });
            }
        };
        Ok(Value::Error(GcPtr::new(ExceptionInfo::new(
            ValueError::Other(message.to_string()),
            message.to_string(),
            None,
            cause,
        ))))
    }
}
