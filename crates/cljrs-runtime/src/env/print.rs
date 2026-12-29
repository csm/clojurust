//! Printing a value from outside the evaluator: a REPL, the command line.
//!
//! Printing realizes lazy sequences, so it runs user code. `Display` cannot
//! return an error from that code; it unwinds, which ends a process that has
//! no evaluator on the stack to catch it.

use cljrs_value::Value;
use cljrs_value::realization::catch_value;

use crate::env::error::{EvalResult, value_error_to_eval_error};
use crate::env::gc_roots::root_value;

/// The readable form of `value`, as `pr-str` gives it, or the error raised by
/// a lazy sequence in it.
pub fn pr_str(value: &Value) -> EvalResult<String> {
    let _root = root_value(value);
    catch_value(|| value.to_string()).map_err(value_error_to_eval_error)
}

/// The readable form of a thrown value for an error report. Its `ex-data` can
/// hold a lazy sequence that fails too; then only its message is shown.
pub fn describe_thrown(thrown: &Value) -> String {
    pr_str(thrown).unwrap_or_else(|_| match thrown.unwrap_meta() {
        Value::Error(error) => error.get().message(),
        other => format!("a {} that cannot be printed", other.type_name()),
    })
}
