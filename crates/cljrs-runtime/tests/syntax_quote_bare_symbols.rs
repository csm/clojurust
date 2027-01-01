//! Syntax quote leaves a symbol bare when no namespace owns its name: `&`,
//! interop such as `.method`, and class names with their package.
//!
//! Every case runs in the tree-walker and in the IR tier. This file flips the
//! process-wide eager-lowering switch, so it lives in its own test binary.

use cljrs_reader::Parser;
use cljrs_runtime::ExecutionMode;
use cljrs_runtime::env::env::Env;
use cljrs_value::Value;

fn eval_pr(mode: ExecutionMode, src: &str) -> String {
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
        result = cljrs_runtime::interp::eval::eval(&form, &mut env)
            .unwrap_or_else(|e| panic!("{mode:?}: {e:?}\n{src}"));
    }
    match result {
        Value::Str(s) => s.get().as_str().to_string(),
        other => panic!("expected a string from pr-str, got a {}", other.type_name()),
    }
}

/// The last form of `src` must be a `pr-str` call.
fn assert_both_tiers(src: &str, expected: &str) {
    for mode in [ExecutionMode::TreeWalk, ExecutionMode::TieredNoJit] {
        assert_eq!(eval_pr(mode, src), expected, "{mode:?}");
    }
}

#[test]
fn only_names_a_namespace_owns_are_qualified() {
    assert_both_tiers(
        "(pr-str `[x map & new .m .-f .. java.util.UUID java.util.Date. P.])",
        "[user/x clojure.core/map & new .m .-f .. java.util.UUID java.util.Date. user/P.]",
    );
}

#[test]
fn a_macro_can_emit_rest_parameters() {
    assert_both_tiers(
        "(defmacro def-rest [name] `(defn ~name [x# & more#] [x# more#]))
         (def-rest f)
         (pr-str [(f 1) (f 1 2 3)])",
        "[[1 nil] [1 (2 3)]]",
    );
}

#[test]
fn a_macro_can_emit_an_arity_with_options() {
    // `defspec` in clojure.test.check has this shape.
    assert_both_tiers(
        "(defmacro def-spec [name]
           `(defn ~name
              ([] (~name 100))
              ([times# & {:keys [~'seed] :as options#}] [times# ~'seed options#])))
         (def-spec f)
         (pr-str [(f) (f 5 :seed 1)])",
        "[[100 nil nil] [5 1 {:seed 1}]]",
    );
}

#[test]
fn a_macro_can_emit_a_rest_pattern() {
    assert_both_tiers(
        "(defmacro head-and-tail [xs] `(let [[x# & more#] ~xs] [x# more#]))
         (defn f [xs] (head-and-tail xs))
         (pr-str (f [1 2 3]))",
        "[1 (2 3)]",
    );
}

#[test]
fn a_macro_can_emit_interop() {
    assert_both_tiers(
        "(defrecord P [a])
         (defmacro upper [s] `(.toUpperCase ~s))
         (defmacro field-a [p] `(.-a ~p))
         (defmacro uuid-instance? [x] `(instance? java.util.UUID ~x))
         (defn f [s p u] [(upper s) (field-a p) (uuid-instance? u) (uuid-instance? s)])
         (pr-str (f \"a\" (->P 7) (random-uuid)))",
        "[\"A\" 7 true false]",
    );
}
