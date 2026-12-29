//! `clojure.test` against the answers of Clojure 1.12.

use cljrs_reader::Parser;
use cljrs_runtime::tiered::{Env, eval};
use cljrs_runtime::{ExecutionMode, Runtime};
use cljrs_value::Value;

/// `reports` gives the result of a function and the `[type actual message
/// context]` of each report it made.
const PRELUDE: &str = "
    (require '[clojure.test :as t :refer [are deftest is testing]])
    (defn boom [] (throw (ex-info \"kaboom 42\" {})))
    (defn twice [x] (* 2 x))
    (def log (atom []))
    (defn note! [x] (swap! log conj x))
    (defn reports [f]
      (let [seen (atom [])
            result (binding [t/report (fn [m]
                                        (swap! seen conj
                                               [(:type m)
                                                (when (= :fail (:type m)) (:actual m))
                                                (:message m)
                                                (t/testing-contexts-str)]))]
                     (f))]
        [result @seen]))
    (defn types [f] (mapv first (second (reports f))))
    (defn counters [f]
      (binding [t/report (fn [m] (t/inc-report-counter (:type m)))
                t/*report-counters* (atom {})]
        (f)
        @t/*report-counters*))";

fn run(src: &str, env: &mut Env) -> Value {
    let mut parser = Parser::new(src.to_string(), "<test>".to_string());
    let mut result = Value::Nil;
    for form in parser.parse_all().expect("parse error") {
        result = eval(&form, env).unwrap_or_else(|e| panic!("{src}: {e:?}"));
    }
    result
}

/// Evaluate `setup`, then compare each form with the form for its value.
fn assert_results(setup: &'static str, cases: &'static [(&str, &str)]) {
    // Loading `clojure.test` expands and lowers deeply nested macros, which
    // needs more than the 2 MB of a test thread.
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            let runtime = Runtime::builder()
                .execution_mode(ExecutionMode::Tiered)
                .build()
                .expect("runtime");
            cljrs_stdlib::install(&runtime);
            let mut env = Env::new(runtime.globals().clone(), "user");
            run(PRELUDE, &mut env);
            run(setup, &mut env);
            for (form, expected) in cases {
                let expected = run(expected, &mut env);
                assert_eq!(run(form, &mut env), expected, "{form}");
            }
        })
        .expect("thread")
        .join()
        .expect("test thread");
}

#[test]
fn is_reports_the_values_of_a_function_call() {
    assert_results(
        "",
        &[
            ("(reports #(is (= 1 1)))", "[true [[:pass nil nil \"\"]]]"),
            ("(reports #(is (twice 4)))", "[8 [[:pass nil nil \"\"]]]"),
            (
                "(reports #(is (= 5 (twice 1)) \"m\"))",
                "[false [[:fail '(not (= 5 2)) \"m\" \"\"]]]",
            ),
            (
                "(reports #(is (even? (inc 2))))",
                "[false [[:fail '(not (even? 3)) nil \"\"]]]",
            ),
            // A macro and a special form are reported as a whole.
            (
                "(reports #(is (and true nil)))",
                "[nil [[:fail nil nil \"\"]]]",
            ),
            (
                "(reports #(is (let [x nil] x)))",
                "[nil [[:fail nil nil \"\"]]]",
            ),
            ("(types #(is nil))", "[:fail]"),
            ("(types #(is (twice (boom))))", "[:error]"),
            // Each argument is evaluated once.
            (
                "(let [n (atom 0)] (reports #(is (= 5 (swap! n inc)))) @n)",
                "1",
            ),
            (
                "(second (reports #(testing \"a\" (testing \"b\" (is (= 1 1))))))",
                "[[:pass nil nil \"a b\"]]",
            ),
        ],
    );
}

#[test]
fn assert_expr_takes_a_new_kind_of_assertion() {
    assert_results(
        "(defmethod t/assert-expr 'close? [msg form]
           (let [[_ a b] form]
             `(let [d# (- ~a ~b)]
                (t/do-report {:type (if (< -1 d# 1) :pass :fail)
                              :message ~msg :expected '~form :actual d#}))))
         (defmethod t/assert-expr 'my.lib/thrown? [msg _]
           `(t/do-report {:type :mine :message ~msg}))",
        &[
            (
                "(second (reports #(is (close? 5 2) \"m\")))",
                "[[:fail 3 \"m\" \"\"]]",
            ),
            ("(types #(is (close? 2 2)))", "[:pass]"),
            ("(types #(is (my.lib/thrown? (boom))))", "[:mine]"),
            // Without a method of its own it is `thrown?`.
            ("(types #(is (p/thrown? (boom))))", "[:pass]"),
            ("(types #(is (t/thrown? Exception (twice 1))))", "[:fail]"),
        ],
    );
}

#[test]
fn are_checks_the_number_of_arguments() {
    assert_results(
        "(defn expansion-error [form]
           (try (eval form) nil (catch Throwable e (ex-message e))))",
        &[
            (
                "(types #(are [x y] (= x (twice y)) 2 1 4 2 7 3))",
                "[:pass :pass :fail]",
            ),
            ("(types #(are [] true))", "[]"),
            (
                "(expansion-error '(clojure.test/are [x y] (= x y) 1 1 2))",
                "\"The number of args doesn't match are's argv.\"",
            ),
        ],
    );
}

#[test]
fn a_test_is_found_and_run_through_its_var() {
    assert_results(
        "(deftest passes (is true))
         (deftest uncaught (boom))
         (t/deftest- hidden (is true))
         (t/with-test (defn half [x] (/ x 2)) (is (= 2 (half 4))))
         (binding [t/*load-tests* false]
           (eval '(clojure.test/deftest never (clojure.test/is false))))",
        &[
            (
                "(types #(t/test-var #'passes))",
                "[:begin-test-var :pass :end-test-var]",
            ),
            // Calling the function runs the test in the same way.
            ("(types passes)", "[:begin-test-var :pass :end-test-var]"),
            (
                "(types #(t/test-var #'uncaught))",
                "[:begin-test-var :error :end-test-var]",
            ),
            (
                "(types #(t/test-var #'half))",
                "[:begin-test-var :pass :end-test-var]",
            ),
            ("(half 4)", "2"),
            ("(:private (meta #'hidden))", "true"),
            ("(resolve 'never)", "nil"),
            ("(types #(t/test-var #'twice))", "[]"),
        ],
    );
}

#[test]
fn fixtures_wrap_the_namespace_and_each_test() {
    assert_results(
        "(ns fixed (:require [clojure.test :as t :refer [deftest is]]))
         (deftest one (user/note! :test) (is true))
         (deftest two (user/note! :test) (is false))
         (defn around [k] (fn [f] (user/note! [k :in]) (f) (user/note! [k :out])))
         (t/use-fixtures :once (around :replaced))
         (t/use-fixtures :once (around :once))
         (t/use-fixtures :each (around :a) (around :b))
         (ns bare (:require [clojure.test :refer [deftest is]]))
         (deftest three (user/note! :test) (is true))
         (ns user)
         (defn noted [f] (reset! log []) (types f) @log)",
        &[
            (
                "(noted #(t/test-ns 'fixed))",
                "(let [each [[:a :in] [:b :in] :test [:b :out] [:a :out]]]
                   (vec (concat [[:once :in]] each each [[:once :out]])))",
            ),
            (
                "(noted #(t/test-vars [#'fixed/one #'bare/three]))",
                "(let [each [[:a :in] [:b :in] :test [:b :out] [:a :out]]]
                   (vec (concat [[:once :in]] each [[:once :out]] [:test])))",
            ),
            ("(noted #(t/test-var #'fixed/one))", "[:test]"),
            (
                "(try (t/use-fixtures :nope identity) (catch Throwable _ :refused))",
                ":refused",
            ),
        ],
    );
}

#[test]
fn a_run_returns_its_summary() {
    assert_results(
        "(ns sum.a (:require [clojure.test :refer [deftest is]]))
         (deftest one (is true) (is false))
         (deftest two (is (user/boom)))
         (ns sum.b (:require [clojure.test :refer [deftest is]]))
         (deftest three (is true))
         (ns sum.hook (:require [clojure.test :refer [deftest is]]))
         (deftest never (is false))
         (defn test-ns-hook [] (is true))
         (ns user)
         (def printed (atom nil))
         (defmacro quietly [form]
           `(let [result# (atom nil)]
              (reset! printed (with-out-str (reset! result# ~form)))
              (deref result#)))",
        &[
            (
                "(quietly (t/run-tests 'sum.a))",
                "{:type :summary :test 2 :pass 1 :fail 1 :error 1}",
            ),
            (
                "(quietly (t/run-tests 'sum.b))",
                "{:type :summary :test 1 :pass 1 :fail 0 :error 0}",
            ),
            (
                "@printed",
                "(str \"\\nTesting sum.b\\n\\nRan 1 tests containing 1 assertions.\\n\"
                      \"0 failures, 0 errors.\\n\")",
            ),
            (
                "(quietly (t/run-tests 'sum.a (find-ns 'sum.b)))",
                "{:type :summary :test 3 :pass 2 :fail 1 :error 1}",
            ),
            (
                "(quietly (t/run-all-tests (re-pattern \"sum[.].\")))",
                "{:type :summary :test 3 :pass 2 :fail 1 :error 1}",
            ),
            (
                "(quietly (t/test-ns 'sum.hook))",
                "{:test 0 :pass 1 :fail 0 :error 0}",
            ),
            (
                "(quietly (t/run-test sum.b/three))",
                "{:type :summary :test 1 :pass 1 :fail 0 :error 0}",
            ),
            ("(t/successful? {:fail 0 :error 0})", "true"),
            ("(t/successful? {:fail 0 :error 1})", "false"),
            (
                "(try (t/test-ns 'no.such.ns) (catch Throwable e (ex-message e)))",
                "\"No namespace: no.such.ns found\"",
            ),
        ],
    );
}

#[test]
fn a_failure_is_printed_with_its_context() {
    assert_results(
        "(deftest wrong (testing \"outer\" (testing \"inner\" (is (= 5 (twice 1)) \"why\"))))",
        &[(
            "(with-out-str (t/test-var #'wrong))",
            "(str \"\\nFAIL in (wrong)\\nouter inner\\nwhy\\n\"
                  \"expected: (= 5 (twice 1))\\n  actual: (not (= 5 2))\\n\")",
        )],
    );
}

#[test]
fn counters_count_what_is_reported() {
    assert_results(
        "",
        &[
            (
                "(counters #(do (is true) (is true) (is false)))",
                "{:pass 2 :fail 1}",
            ),
            // Outside a run there is nothing to count.
            ("(t/inc-report-counter :pass)", "nil"),
        ],
    );
}
