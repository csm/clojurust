#![allow(clippy::result_large_err)]
#![allow(clippy::type_complexity)]
#![allow(clippy::arc_with_non_send_sync)]

mod array_list;
mod bitops;
// The `builtins` module keeps its name so the `cljrs_runtime::builtins::builtins`
// path matches the pre-merge `cljrs_runtime::builtins::builtins` path.
#[allow(clippy::module_inception)]
pub mod builtins;
pub mod chunk;
pub mod form;
mod jvm_statics;
mod new;
mod predicates;
mod records;
mod regex;
pub mod special;
mod taps;
mod time;
pub mod transients;
pub mod util;

pub use special::*;
pub use util::*;
