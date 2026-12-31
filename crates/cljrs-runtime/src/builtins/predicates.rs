//! Type predicates that need the native representation of a value.

use cljrs_value::{Value, ValueResult};

/// `(bytes? x)`: true if x is a byte array.
pub fn builtin_bytes_q(args: &[Value]) -> ValueResult<Value> {
    Ok(Value::Bool(matches!(
        args[0].unwrap_meta(),
        Value::ByteArray(_)
    )))
}
