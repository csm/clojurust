//! `ns`, `in-ns` and `require` under a `binding` of `*ns*` change that binding
//! and not the root value.

use cljrs_reader::Parser;
use cljrs_runtime::env::env::Env;
use cljrs_value::Value;

/// Evaluate `src` in a fresh runtime. `(here)` is the name in `*ns*`.
fn assert_true(src: &str) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("lib.cljc"), "(ns lib) (def x 1)").unwrap();
    std::fs::write(dir.path().join("broken.cljc"), "(ns broken) (def").unwrap();
    let globals = cljrs_runtime::Runtime::builder()
        .source_paths(vec![dir.path().into()])
        .build()
        .expect("runtime")
        .into_globals();
    let mut env = Env::new(globals, "user");
    let src = format!("(create-ns 'other) (defn here [] (ns-name *ns*)) {src}");
    let mut parser = Parser::new(src.clone(), "<test>".to_string());
    let mut result = Value::Nil;
    for form in parser.parse_all().expect("parse error") {
        result = cljrs_runtime::interp::eval::eval(&form, &mut env)
            .unwrap_or_else(|e| panic!("{e:?}\n{src}"));
    }
    assert_eq!(result, Value::Bool(true), "{src}");
}

#[test]
fn require_leaves_both_values_alone() {
    assert_true(
        "(def inside (binding [*ns* (find-ns 'other)] (require 'lib) (here)))
         (= ['other 'user 1] [inside (here) lib/x])",
    );
    assert_true(
        "(def inside
           (binding [*ns* (find-ns 'other)]
             (try (require 'broken) (catch :default _ (here)))))
         (= ['other 'user] [inside (here)])",
    );
}

#[test]
fn ns_sets_the_binding() {
    for form in ["(ns third)", "(in-ns 'third)", "(eval '(ns third))"] {
        assert_true(&format!(
            "(def inside (binding [*ns* (find-ns 'other)] {form} (user/here)))
             (= ['third 'user] [inside (here)])"
        ));
    }
}

#[test]
fn later_forms_are_in_the_outer_namespace() {
    assert_true(
        "(binding [*ns* *ns*] (in-ns 'third))
         (def y 1)
         (= 1 user/y)",
    );
    assert_true(
        "(try (binding [*ns* *ns*] (in-ns 'third) (throw (ex-info \"x\" {}))) (catch :default _ nil))
         (def y 1)
         (= 1 user/y)",
    );
}

#[test]
fn a_binding_of_another_var_does_not_hold_the_namespace() {
    assert_true(
        "(def ^:dynamic *d* 1)
         (binding [*d* 2] (in-ns 'third))
         (clojure.core/= 'third (user/here))",
    );
}
