//! A quoted symbol in a function is the same value before and after the function
//! is promoted to IR: its namespace is not part of its name.
//!
//! This file flips the process-wide eager-lowering switch, so it lives in its
//! own test binary.

use cljrs_reader::Parser;
use cljrs_runtime::ExecutionMode;
use cljrs_runtime::env::env::Env;
use cljrs_value::Value;

#[test]
fn a_quoted_symbol_keeps_its_namespace() {
    let src = "(defn f []
                 (let [s 'lib/answer]
                   [(namespace s) (name s) (= s (symbol \"lib\" \"answer\"))
                    (get {(symbol \"lib\" \"answer\") 42} s)
                    (map namespace '[a/b c]) (name 'clojure.core//)]))
               (= (f) [\"lib\" \"answer\" true 42 [\"a\" nil] \"/\"])";
    cljrs_runtime::tiered::force_eager_lowering();
    for mode in [ExecutionMode::TreeWalk, ExecutionMode::TieredNoJit] {
        let globals = cljrs_runtime::Runtime::builder()
            .execution_mode(mode)
            .build()
            .expect("runtime")
            .into_globals();
        let mut env = Env::new(globals, "user");
        let mut parser = Parser::new(src.to_string(), "<test>".to_string());
        let mut result = Value::Nil;
        for form in parser.parse_all().expect("parse error") {
            result = cljrs_runtime::interp::eval::eval(&form, &mut env)
                .unwrap_or_else(|e| panic!("{mode:?}: {e:?}"));
        }
        assert_eq!(result, Value::Bool(true), "{mode:?}");
    }
}
