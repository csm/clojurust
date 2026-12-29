//! Builtins that need the environment are ordinary functions: they work in call
//! position, as a function value, and in a function that was promoted to IR.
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

// ── Namespaces ───────────────────────────────────────────────────────────────

/// A namespace `lib` with an alias and one public var, seen from `user`.
const LIB: &str = "(ns lib (:require [clojure.core :as core]))
                   (def answer 42)
                   (ns user) (alias 'l 'lib)";

#[test]
fn namespace_functions_work_in_a_function() {
    assert_both_tiers(
        &format!(
            "{LIB}
             (defn f []
               [(ns-name (find-ns 'lib)) (ns-name (the-ns 'lib)) (find-ns 'nowhere)
                (keys (ns-interns 'lib)) (keys (ns-publics \"lib\"))
                (contains? (ns-refers 'lib) 'map) (contains? (ns-refers 'lib) 'answer)
                (contains? (ns-map 'lib) 'map) (contains? (ns-map 'lib) 'answer)
                (update-vals (ns-aliases 'lib) ns-name)
                (contains? (set (map ns-name (all-ns))) 'lib)
                (ns-name (create-ns 'fresh))
                (do (remove-ns 'fresh) (find-ns 'fresh))])
             (pr-str (f))"
        ),
        "[lib lib nil (answer) (answer) true false true true {core clojure.core} true fresh nil]",
    );
}

#[test]
fn namespace_functions_are_function_values() {
    assert_both_tiers(
        &format!(
            "{LIB}
             (defn f []
               [(mapv some? (map find-ns ['lib 'nowhere]))
                (mapv (comp keys ns-publics) ['lib])
                (mapv resolve ['map 'l/answer 'nowhere])
                (mapv ns-resolve ['lib] ['answer])
                (apply intern ['lib 'other 7])
                (let [g ns-interns] (sort (keys (g 'lib))))])
             (pr-str (f))"
        ),
        "[[true false] [(answer)] [#'clojure.core/map #'lib/answer nil] [#'lib/answer] \
         #'lib/other (answer other)]",
    );
}

#[test]
fn resolve_looks_in_the_namespace_that_uses_the_macro() {
    assert_both_tiers(
        "(ns lib)
         (defn resolved [syms] (mapv resolve syms))
         (defmacro where [& syms] (mapv str (resolved syms)))
         (ns user) (alias 'l 'lib)
         (def here 1)
         (defn f [] (l/where here l/resolved))
         (pr-str (f))",
        "[\"#'user/here\" \"#'lib/resolved\"]",
    );
}

#[test]
fn ns_resolve_sees_what_the_namespace_can_name() {
    assert_both_tiers(
        &format!(
            "{LIB}
             (defn f [] (mapv (fn [s] (ns-resolve 'lib s)) ['answer 'map 'core/inc 'l/answer]))
             (pr-str (f))"
        ),
        "[#'lib/answer #'clojure.core/map #'clojure.core/inc nil]",
    );
}

#[test]
fn intern_creates_or_rebinds_a_var() {
    assert_both_tiers(
        &format!(
            "{LIB}
             (defn f []
               [(identical? (intern 'lib 'answer) #'l/answer)
                (deref (intern 'lib 'answer))
                (deref (intern (find-ns 'lib) 'answer 43))
                (bound? (intern 'lib 'later))
                (:doc (meta (intern 'lib (with-meta 'documented {{:doc \"text\"}}) 1)))])
             (pr-str (f))"
        ),
        "[true 42 43 false \"text\"]",
    );
}

#[test]
fn a_missing_namespace_is_an_error() {
    assert_both_tiers(
        "(defn message [g] (try (g) (catch :default e (ex-message e))))
         (defn f []
           (mapv message
                 [#(ns-interns 'nowhere) #(ns-aliases 'nowhere) #(ns-resolve 'nowhere 'x)
                  #(intern 'nowhere 'x 1)]))
         (pr-str (distinct (f)))",
        "(\"No namespace: nowhere found\")",
    );
}

// ── Metadata of a reference ──────────────────────────────────────────────────

#[test]
fn alter_meta_and_reset_meta_work_on_every_reference() {
    assert_both_tiers(
        "(def v 1)
         (def a (atom 1 :meta {:k 0}))
         (create-ns 'fresh)
         (defn f []
           (let [refs [#'v a (find-ns 'fresh)]]
             (run! (fn [r] (reset-meta! r {:n 1})) refs)
             [(mapv alter-meta! refs (repeat update) (repeat :n) (repeat inc))
              (mapv meta refs)
              (apply alter-meta! a assoc [:m 3])
              (meta a)
              (try (alter-meta! [1] assoc :k 1) (catch :default e :error))]))
         (pr-str (f))",
        "[[{:n 2} {:n 2} {:n 2}] [{:n 2} {:n 2} {:n 2}] {:n 2, :m 3} {:n 2, :m 3} :error]",
    );
}

// ── Builtins that call back into the evaluator ───────────────────────────────

#[test]
fn evaluator_builtins_are_function_values() {
    assert_both_tiers(
        "(def ^:dynamic *d* 0)
         (def root 1)
         (defn f []
           (let [v (volatile! 1)]
             [(mapv eval ['(+ 1 2) 'root :k])
              (apply alter-var-root [#'root + 10])
              root
              (apply vswap! [v + 1 1])
              @v
              (apply with-bindings* [{#'*d* 5} (fn [] *d*)])]))
         (pr-str (f))",
        "[[3 1 :k] 11 11 3 3 5]",
    );
}

#[test]
fn bound_fn_keeps_the_bindings_of_its_creation() {
    assert_both_tiers(
        "(def ^:dynamic *a* 0)
         (def ^:dynamic *b* 0)
         (defn both [] [*a* *b*])
         (defn f [make]
           (let [g (binding [*a* 1 *b* 1] (binding [*b* 2] (make both)))]
             (binding [*a* 9] [(g) (both)])))
         (pr-str [(f bound-fn*) (f (fn [h] (bound-fn* h))) (f (fn [h] (bound-fn [] (h))))])",
        "[[[1 2] [9 0]] [[1 2] [9 0]] [[1 2] [9 0]]]",
    );
}
