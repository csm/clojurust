//! Metadata on the name of a definition reaches the var, and `vary-meta` works
//! on every value that carries metadata.
//!
//! `clojure.test.check/defspec` needs both: it expands to a `defn` whose name
//! has `(vary-meta name assoc :test …)`, and `clojure.test` finds the test by
//! the `:test` metadata of the var. Every case runs in the tree-walker and in
//! the IR tier. This file flips the process-wide eager-lowering switch, so it
//! lives in its own test binary.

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

// ── vary-meta ────────────────────────────────────────────────────────────────

#[test]
fn vary_meta_gives_any_value_new_metadata() {
    assert_both_tiers(
        "(defn f [x] (vary-meta x assoc :k 1))
         (pr-str (mapv (fn [x] [(= x (f x)) (meta (f x))])
                       ['s [1] {:a 1} (list 1) (with-meta #{1} {:j 2})]))",
        "[[true {:k 1}] [true {:k 1}] [true {:k 1}] [true {:k 1}] [true {:j 2, :k 1}]]",
    );
}

#[test]
fn vary_meta_leaves_its_argument_alone() {
    assert_both_tiers(
        "(defn f [x] (let [y (vary-meta x dissoc :a)] [(meta x) (meta y)]))
         (pr-str (f (with-meta [1] {:a 1})))",
        "[{:a 1} {}]",
    );
}

#[test]
fn vary_meta_is_a_function_value() {
    assert_both_tiers(
        "(defn f [] [(mapv meta (map vary-meta [[1] [2]] [(constantly {:a 1}) (constantly nil)]))
                     (meta (apply vary-meta [1] assoc [:k 1]))])
         (pr-str (f))",
        "[[{:a 1} nil] {:k 1}]",
    );
}

// ── The name of a definition ─────────────────────────────────────────────────

const PICK: &str = "(defn pick [v] (select-keys (meta v) [:k :doc :private :tag]))";

#[test]
fn defn_keeps_the_metadata_of_its_name() {
    assert_both_tiers(
        &format!(
            "{PICK}
             (defn ^:private ^{{:k (+ 1 1)}} f [x] x)
             (defn- ^{{:k 3}} g [x] x)
             (defn ^String h [x] x)
             (pr-str [(pick #'f) (pick #'g) (pick #'h)])"
        ),
        "[{:k 2, :private true} {:k 3, :private true} {:tag String}]",
    );
}

#[test]
fn the_attribute_map_wins_over_the_docstring_and_the_name() {
    assert_both_tiers(
        &format!(
            "{PICK}
             (defn ^{{:k :name :doc \"name\"}} f \"docstring\" {{:k :attributes}} [x] x)
             (defn ^{{:k :name}} g \"docstring\" {{:doc \"attributes\"}} [x] x)
             (defn h {{:arglists '([a] [a b])}} [& args] args)
             (defmacro ^{{:k :name}} m {{:arglists '([form]) :k :attributes}} [& body] body)
             (pr-str [(pick #'f) (pick #'g) (:arglists (meta #'h))
                      (:k (meta #'m)) (:arglists (meta #'m))])"
        ),
        "[{:k :attributes, :doc \"docstring\"} {:k :name, :doc \"attributes\"} ([a] [a b]) \
         :attributes ([form])]",
    );
}

#[test]
fn metadata_a_macro_puts_on_a_name_is_evaluated() {
    // `defspec` in clojure.test.check has this shape.
    assert_both_tiers(
        "(defmacro deftest-of [name value]
           `(defn ~(vary-meta name assoc :test `(fn [] [~value (~name)]) :n (list `inc 1))
              {:arglists '([])}
              []
              :called))
         (deftest-of ^String t 42)
         (defmacro def-of [name] `(def ~(vary-meta name assoc :k '(+ 1 1)) 1))
         (def-of ^{:j (+ 2 2)} d)
         (pr-str [((:test (meta #'t))) (:n (meta #'t)) (:tag (meta #'t))
                  (select-keys (meta #'d) [:j :k])])",
        "[[42 :called] 2 String {:j 4, :k 2}]",
    );
}
