//! A `let` that builds a collection through a chain of `assoc` or `conj` is
//! evaluated on a transient. That must not show: the result is the one of the
//! calls as written.
//!
//! The expected values are those of Clojure 1.12. Every case runs in the
//! tree-walker and in the IR tier. This file flips the process-wide
//! eager-lowering switch, so it lives in its own test binary.

use cljrs_reader::Parser;
use cljrs_runtime::ExecutionMode;
use cljrs_runtime::env::env::Env;
use cljrs_value::Value;

const TIERS: [ExecutionMode; 2] = [ExecutionMode::TreeWalk, ExecutionMode::TieredNoJit];

fn eval_all(mode: ExecutionMode, src: &str) -> Result<String, String> {
    cljrs_runtime::tiered::force_eager_lowering();
    let globals = cljrs_runtime::Runtime::builder()
        .execution_mode(mode)
        .build()
        .expect("runtime")
        .into_globals();
    let mut env = Env::new(globals, "user");
    let mut parser = Parser::new(src.to_string(), "<test>".to_string());
    let mut result = Value::Nil;
    for form in parser.parse_all().expect("parse error") {
        result = cljrs_runtime::interp::eval::eval(&form, &mut env).map_err(|e| e.to_string())?;
    }
    Ok(format!("{result}"))
}

fn assert_all(cases: &[(&str, &str)]) {
    for (src, expected) in cases {
        for mode in TIERS {
            assert_eq!(
                eval_all(mode, src).as_deref(),
                Ok(*expected),
                "{mode:?}\n{src}"
            );
        }
    }
}

#[test]
fn a_local_or_a_var_can_take_the_name() {
    assert_all(&[
        (
            "(defn f [assoc m] (let [a (assoc m 1 2) b (assoc a 3 4)] b)) (f vector 0)",
            "[[0 1 2] 3 4]",
        ),
        (
            "(defn f [m] (let [conj vector a (conj m 1) b (conj a 2)] b)) (f 0)",
            "[[0 1] 2]",
        ),
        (
            "(defn conj [& xs] (vec xs))
             (defn f [m] (let [a (conj m 1) b (conj a 2)] b))
             (f 0)",
            "[[0 1] 2]",
        ),
    ]);
}

#[test]
fn metadata_is_kept() {
    assert_all(&[
        (
            "(defn f [m] (let [a (assoc m :a 1) b (assoc a :b 2)] (meta b))) (f ^{:x 1} {})",
            "{:x 1}",
        ),
        (
            "(defn f [c] (let [a (conj c 1) b (conj a 2)] [b (meta b)]))
             [(f ^{:x 1} []) (f ^{:x 1} #{1})]",
            "[[[1 2] {:x 1}] [#{1 2} {:x 1}]]",
        ),
    ]);
}

#[test]
fn a_collection_without_a_transient_is_evaluated_once() {
    assert_all(&[(
        "(def n (atom 0))
         (defn f [] (let [a (assoc (do (swap! n inc) (sorted-map)) 1 2) b (assoc a 3 4)] [b @n]))
         (f)",
        "[{1 2, 3 4} 1]",
    )]);
}

#[test]
fn assoc_wants_a_value_for_every_key() {
    for mode in TIERS {
        let src = "(defn f [m] (let [a (assoc m :a 1 :b) b (assoc a :c 3)] b)) (f {})";
        assert!(eval_all(mode, src).is_err(), "{mode:?}");
    }
}
