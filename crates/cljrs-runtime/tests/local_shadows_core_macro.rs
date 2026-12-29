//! A local hides the core macro of the same name, also where that macro is a
//! special form here (`fn`, `let`, `loop`, …), and the code that a core macro
//! or a syntax-quote writes never means a local of the caller.
//!
//! The expected values are those of Clojure 1.12. Every case runs in the
//! tree-walker and in the IR tier. This file flips the process-wide
//! eager-lowering switch, so it lives in its own test binary.

use cljrs_reader::Parser;
use cljrs_runtime::ExecutionMode;
use cljrs_runtime::env::env::Env;
use cljrs_value::Value;

/// `args` returns its arguments as a vector, so a call of a local shows what
/// the local got.
const PRELUDE: &str = "(defn args [& xs] (vec xs)) (defprotocol P (pm [_ a]))";

fn eval_pr(mode: ExecutionMode, src: &str) -> String {
    cljrs_runtime::tiered::force_eager_lowering();
    let globals = cljrs_runtime::Runtime::builder()
        .execution_mode(mode)
        .build()
        .expect("runtime")
        .into_globals();
    let mut env = Env::new(globals, "user");
    let mut parser = Parser::new(format!("{PRELUDE}\n{src}"), "<test>".to_string());
    let mut result = Value::Nil;
    for form in parser.parse_all().expect("parse error") {
        result = cljrs_runtime::interp::eval::eval(&form, &mut env)
            .unwrap_or_else(|e| panic!("{mode:?}: {e:?}\n{src}"));
    }
    format!("{result}")
}

fn assert_all(cases: &[(&str, &str)]) {
    for (src, expected) in cases {
        for mode in [ExecutionMode::TreeWalk, ExecutionMode::TieredNoJit] {
            assert_eq!(eval_pr(mode, src), *expected, "{mode:?}\n{src}");
        }
    }
}

#[test]
fn a_parameter_hides_the_macro_of_its_name() {
    assert_all(&[
        ("(defn f [fn] (fn 1 [2] 3)) (f args)", "[1 [2] 3]"),
        ("(defn f [let] (let [1 2] 3)) (f args)", "[[1 2] 3]"),
        ("(defn f [loop] (loop [1 2] 3)) (f args)", "[[1 2] 3]"),
        ("(defn f [defn] (defn 1 [2] 3)) (f args)", "[1 [2] 3]"),
        ("(defn f [and] (and false 5)) (f args)", "[false 5]"),
        ("(defn f [when] (when false 5)) (f args)", "[false 5]"),
        ("(defn f [& [cond]] (cond 1 2)) (f args)", "[1 2]"),
    ]);
}

#[test]
fn a_destructured_name_hides_the_macro_of_its_name() {
    assert_all(&[
        (
            "(defn f [{:keys [fn]}] (fn 1 [2] 3)) (f {:fn args})",
            "[1 [2] 3]",
        ),
        (
            "(defn f [{:keys [cond]}] (cond 1 2)) (f {:cond args})",
            "[1 2]",
        ),
        ("(defn f [[when]] (when false 5)) (f [args])", "[false 5]"),
        (
            "(defn f [{:keys [fn]}] (mapv #(fn %) [1 2])) (f {:fn args})",
            "[[1] [2]]",
        ),
    ]);
}

#[test]
fn every_binding_form_hides_macros() {
    assert_all(&[
        (
            "(defn f [g] (let [when g] (when false 5))) (f args)",
            "[false 5]",
        ),
        (
            "(defn f [] (letfn [(cond [a b] [:c a b])] (cond 1 2))) (f)",
            "[:c 1 2]",
        ),
        (
            "(defn f [g] (loop [when g i 0] (if (< i 2) (recur when (inc i)) (when false 5))))
             (f args)",
            "[false 5]",
        ),
        (
            "(defn f [] (try (throw (ex-info \"x\" {})) (catch :default when (let [x when] (nil? x)))))
             (f)",
            "false",
        ),
        (
            "(defn f [g] ((fn when [n] (if (zero? n) :end (when (dec n)))) 3)) (f args)",
            ":end",
        ),
    ]);
}

#[test]
fn a_method_body_sees_the_hidden_macro() {
    assert_all(&[
        (
            "(defn f [{:keys [fn]}] (reify P (pm [_ a] (let [[x y] (fn a (vec [2]))] [x y]))))
             (pm (f {:fn args}) 1)",
            "[1 [2]]",
        ),
        (
            "(defrecord Q [fn] P (pm [_ a] (fn a))) (pm (->Q args) 1)",
            "[1]",
        ),
    ]);
}

#[test]
fn a_macro_is_hidden_only_in_the_scope_of_the_local() {
    assert_all(&[
        (
            "(defn f [g] [(let [when g] (when false 5)) (when false 5)]) (f args)",
            "[[false 5] nil]",
        ),
        // The initializer comes before the binding.
        (
            "(defn f [] (let [when (when true 1) y when] [when y])) (f)",
            "[1 1]",
        ),
        // A caller's local says nothing about the body of the function called.
        (
            "(defn callee [x] (when x 5)) (defn f [when] (callee true)) (f args)",
            "5",
        ),
    ]);
}

#[test]
fn the_special_forms_of_clojure_are_never_hidden() {
    assert_all(&[
        ("(defn f [if] (if false 1 2)) (f args)", "2"),
        ("(defn f [do] (do 1 2)) (f args)", "2"),
        ("(defn f [quote] 'x) (f args)", "x"),
    ]);
}

#[test]
fn a_qualified_name_means_the_macro() {
    assert_all(&[
        (
            "(defn f [fn] ((clojure.core/fn [x] (fn x)) 1)) (f args)",
            "[1]",
        ),
        (
            "(defn f [when] [(clojure.core/when false 5) (when 1)]) (f args)",
            "[nil [1]]",
        ),
    ]);
}

#[test]
fn core_macros_do_not_mean_locals_of_the_caller() {
    assert_all(&[
        (
            "(defn f [first seq rest next] (for [x [1 2]] [x first])) (f 1 2 3 4)",
            "([1 1] [2 1])",
        ),
        (
            "(defn f [first seq rest next count nth]
               (let [a (atom [])] (doseq [x [1 2]] (swap! a conj x)) @a))
             (f 1 2 3 4 5 6)",
            "[1 2]",
        ),
        (
            "(defn f [when let fn loop if-not not]
               [(cond-> 1 true inc) (if-let [a 1] a) (when-not false 1) (and 1 2) (or nil 3)])
             (f 1 2 3 4 5 6)",
            "[2 1 1 2 3]",
        ),
    ]);
}

#[test]
fn syntax_quoted_code_does_not_mean_locals_of_the_caller() {
    assert_all(&[(
        "(defmacro twice [x] `(let [y# ~x] ((fn [z#] (when true [z# y#])) y#)))
         (defn f [let fn when] (twice 1))
         (f 1 2 3)",
        "[1 1]",
    )]);
}

#[test]
fn syntax_quote_writes_the_names_that_clojure_writes() {
    assert_all(&[
        (
            "(defmacro m [x] `(let [r# (atom ~x)] (swap! r# inc) @r#)) (m 1)",
            "2",
        ),
        (
            "`[fn let and defn await if def]",
            "[clojure.core/fn clojure.core/let clojure.core/and clojure.core/defn \
             clojure.core/await if def]",
        ),
        ("`@a", "(clojure.core/deref user/a)"),
        ("`#'a", "(var user/a)"),
    ]);
}

#[test]
fn a_type_hint_does_not_keep_a_macro_call_from_expanding() {
    assert_all(&[("(defn f [x] (inc ^long (if-let [y x] y 0))) (f 1)", "2")]);
}
