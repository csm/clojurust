//! A `def` in a function that runs as IR defines the var, and the name of a
//! local function touches no var.
//!
//! `crates/cljrs-compiler/tests/jit_def_and_local_cells.rs` checks the same for
//! native code. This file flips the process-wide eager-lowering switch, so it
//! lives in its own test binary.

use cljrs_reader::Parser;
use cljrs_runtime::ExecutionMode;
use cljrs_runtime::env::env::Env;
use cljrs_value::Value;

/// The last form of `src` must evaluate to true in both tiers.
fn assert_true(src: &str) {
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
                .unwrap_or_else(|e| panic!("{mode:?}: {e:?}\n{src}"));
        }
        assert_eq!(result, Value::Bool(true), "{mode:?}\n{src}");
    }
}

#[test]
fn def_in_a_function_defines_the_var() {
    assert_true("(defn define [n] (def x n)) (define 1) (define 2) (= 2 x)");
    assert_true("(defn define [] (defn f [n] (inc n))) (define) (= 2 (f 1))");
}

#[test]
fn def_in_a_function_returns_the_var() {
    assert_true("(defn define [] (def x 1)) (identical? (define) (resolve 'x))");
}

#[test]
fn a_docstring_is_not_the_value() {
    assert_true("(defn define [] (def x \"doc\" 1)) (define) (= 1 x)");
    assert_true("(defn define [] (def x \"value\")) (define) (= \"value\" x)");
}

#[test]
fn a_local_function_name_touches_no_var() {
    assert_true(
        "(def down :mine)
         (defn letfn-down [n] (letfn [(down [x] (if (pos? x) (down (dec x)) x))] (down n)))
         (defn fn-down [n] ((fn down [x] (if (pos? x) (down (dec x)) x)) n))
         (and (= 0 (letfn-down 3) (fn-down 3)) (= :mine down))",
    );
    assert_true(
        "(defn fn-down [n] ((fn down [x] (if (pos? x) (down (dec x)) x)) n))
         (fn-down 3)
         (nil? (resolve 'down))",
    );
}
