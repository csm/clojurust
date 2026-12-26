use std::sync::Arc;

use cljrs_reader::Parser;
use cljrs_runtime::env::env::{Env, GlobalEnv};
use cljrs_value::Value;

fn make_env() -> (Arc<GlobalEnv>, Env) {
    let globals = cljrs_runtime::Runtime::builder()
        .execution_mode(cljrs_runtime::ExecutionMode::TreeWalk)
        .build()
        .expect("runtime")
        .into_globals();
    let env = Env::new(globals.clone(), "user");
    (globals, env)
}

fn eval_fresh(src: &str) -> Result<Value, String> {
    let (_, mut env) = make_env();
    let mut parser = Parser::new(src.to_string(), "<test>".to_string());
    let forms = parser.parse_all().map_err(|e| format!("parse: {e:?}"))?;
    let mut result = Value::Nil;
    for form in forms {
        result = cljrs_runtime::interp::eval::eval(&form, &mut env)
            .map_err(|e| format!("eval: {e:?}"))?;
    }
    Ok(result)
}

fn shows(src: &str) -> String {
    let wrapped = format!("(pr-str {src})");
    match eval_fresh(&wrapped).unwrap_or_else(|e| panic!("{src}\n{e}")) {
        Value::Str(s) => s.get().clone(),
        other => panic!("{src}: expected a string, got {other:?}"),
    }
}

#[test]
fn core_regressions() {
    for (src, expected) in [
        ("(= #{0 1 2} (set (concat [0] #{1 2})))", "true"),
        ("(-' 2)", "-2"),
        (
            "(mapv Math/round [-4.5 -1.5 -0.5 0.5 1.5 0.49999999999999994 4503599627370497.0])",
            "[-4 -1 0 1 2 0 4503599627370497]",
        ),
        ("(condp + 1 1 :>> inc :miss)", "3"),
        ("(as-> 0 x (inc x) (* x 3))", "3"),
        ("(as-> 5 x)", "5"),
        ("(sort [])", "()"),
        ("(sort-by identity [])", "()"),
        (
            "(meta (update-keys (with-meta {:a 1} {:tag true}) identity))",
            "{:tag true}",
        ),
        (
            "(meta (update-vals (with-meta {:a 1} {:tag true}) inc))",
            "{:tag true}",
        ),
    ] {
        assert_eq!(shows(src), expected, "{src}");
    }
}

#[test]
fn additional_core_functions() {
    assert_eq!(shows("(vec (lazy-cat [1] [2 3]))"), "[1 2 3]");
    assert_eq!(shows("(vec (reductions + [1 2 3]))"), "[1 3 6]");
    assert_eq!(shows("(vec (reductions + 10 [1 2 3]))"), "[10 11 13 16]");
    assert_eq!(
        shows("(let [a (atom 1)] [(reset-vals! a 2) (swap-vals! a + 3)])"),
        "[[1 2] [2 5]]"
    );
    assert_eq!(
        shows("(let [a (atom 0)] (while (< @a 3) (swap! a inc)) @a)"),
        "3"
    );
}

#[test]
fn edge_cases() {
    for (src, expected) in [
        (
            "(vec (concat (sorted-set 2 1) (long-array [3 4])))",
            "[1 2 3 4]",
        ),
        ("(vec (concat (sorted-map :a 1)))", "[[:a 1]]"),
        (
            "(do (defrecord Box [v]) (= #{[:v 1]} (set (concat (->Box 1)))))",
            "true",
        ),
        ("(-' -9223372036854775808)", "9223372036854775808N"),
        (
            "(mapv str [(+' 9223372036854775807 1) (*' 9223372036854775807 2) (inc' 9223372036854775807) (dec' -9223372036854775808)])",
            "[\"9223372036854775808\" \"18446744073709551614\" \"9223372036854775808\" \"-9223372036854775809\"]",
        ),
        (
            "(let [a (atom 0) s (lazy-cat [1] (do (swap! a inc) [2]))] [(first s) @a (vec s) @a])",
            "[1 0 [1 2] 1]",
        ),
        (
            "(let [a (atom 0)] [(condp (do (swap! a inc) =) (do (swap! a inc) 2) 1 :a 2 :b) @a])",
            "[:b 2]",
        ),
        (
            "(try (condp = 1 2 :no) (catch Exception e :thrown))",
            ":thrown",
        ),
        (
            "(try (doall (concat [1] 42)) (catch Exception e :thrown))",
            ":thrown",
        ),
        (
            "(vec (reductions (fn [a x] (if (= x 2) (reduced (+ a x)) (+ a x))) 0 [1 2 3]))",
            "[0 1 3]",
        ),
        (
            "(let [a (atom 0) hits (atom [])] (add-watch a :w (fn [k r old new] (swap! hits conj [old new]))) [(reset-vals! a 1) (swap-vals! a inc) @hits])",
            "[[0 1] [1 2] [[0 1] [1 2]]]",
        ),
        ("(vec (reductions + (reduced 5) [1 2]))", "[5]"),
        // NaN is unequal to itself; the CAS retry must still terminate.
        ("(reset-vals! (shared-atom ##NaN) 3)", "[##NaN 3]"),
        (
            "(swap-vals! (shared-atom \"a\") str \"b\")",
            "[\"a\" \"ab\"]",
        ),
    ] {
        assert_eq!(shows(src), expected, "{src}");
    }
}
