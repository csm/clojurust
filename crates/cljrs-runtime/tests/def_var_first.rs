//! `def` creates its var before it computes the value, and `(def name)` does not
//! undo an earlier definition.
//!
//! This file flips the process-wide eager-lowering switch, so it lives in its
//! own test binary.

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
fn the_value_can_name_the_var() {
    assert_true("(def node [:ref #'node]) (identical? #'node (second @#'node))");
    assert_true("(defonce node [:ref #'node]) (identical? #'node (second node))");
}

#[test]
fn a_redefinition_sees_the_old_value() {
    assert_true("(def n 1) (def n (inc n)) (= 2 n)");
}

#[test]
fn a_referred_name_keeps_its_meaning_in_the_value() {
    assert_true("(def inc (comp inc inc)) (= 3 (inc 1))");
}

#[test]
fn a_definition_that_fails_leaves_the_var_unbound() {
    assert_true(
        "(try (def broken (throw (ex-info \"no value\" {}))) (catch :default _ nil))
         (and (not (bound? (resolve 'broken)))
              (= :unbound (try broken (catch :default _ :unbound)))
              (= 1 @(defonce broken 1)))",
    );
    assert_true(
        "(def kept 1)
         (try (def kept (throw (ex-info \"no value\" {}))) (catch :default _ nil))
         (= 1 kept)",
    );
}

#[test]
fn a_declaration_keeps_the_value() {
    assert_true("(def kept 1) (declare kept) (def kept) (= 1 kept)");
    assert_true("(def kept 1) (def kept nil) (nil? kept)");
}
