//! The metadata of a var names the var: `:name` and `:ns`, whichever form
//! defined it.

use cljrs_reader::Parser;
use cljrs_runtime::env::env::Env;
use cljrs_value::Value;

/// Evaluate `src` in a fresh runtime. `(id v)` is the name and the namespace
/// that the metadata of the var `v` gives.
fn eval_pr(src: &str) -> String {
    let globals = cljrs_runtime::Runtime::builder()
        .build()
        .expect("runtime")
        .into_globals();
    let mut env = Env::new(globals, "user");
    let src =
        format!("(defn id [v] ((juxt :name (comp ns-name :ns)) (meta v))) (pr-str (do {src}))");
    let mut parser = Parser::new(src.clone(), "<test>".to_string());
    let mut result = Value::Nil;
    for form in parser.parse_all().expect("parse error") {
        result = cljrs_runtime::interp::eval::eval(&form, &mut env)
            .unwrap_or_else(|e| panic!("{e:?}\n{src}"));
    }
    match result {
        Value::Str(s) => s.get().as_str().to_string(),
        other => panic!("expected a string, got a {}", other.type_name()),
    }
}

#[test]
fn every_definition_names_its_var() {
    for form in [
        "(def x 1)",
        "(def ^:k x \"doc\" 1)",
        "(def x)",
        "(defonce x 1)",
        "(declare x)",
        "(defn x [] 1)",
        "(defn- x \"doc\" {:k 1} [] 1)",
        "(defmacro x [] 1)",
        "(defmulti x identity)",
        "(defprotocol P (x [_]))",
        "(intern 'user 'x)",
        "(intern 'user (with-meta 'x {:k 1}) 1)",
        "((fn [] (def x 1)))",
    ] {
        assert_eq!(
            eval_pr(&format!("{form} (id (resolve 'x))")),
            "[x user]",
            "{form}"
        );
    }
}

#[test]
fn core_vars_have_a_name() {
    assert_eq!(
        eval_pr("(mapv id [#'map #'when #'meta])"),
        "[[map clojure.core] [when clojure.core] [meta clojure.core]]"
    );
}

#[test]
fn a_definition_keeps_the_other_keys() {
    assert_eq!(
        eval_pr(
            "(def ^{:name :mine :ns :mine :k 1} x \"doc\" 1) [(id #'x) ((juxt :k :doc) (meta #'x))]"
        ),
        "[[x user] [1 \"doc\"]]"
    );
}

#[test]
fn the_name_is_a_symbol_and_the_ns_a_namespace() {
    assert_eq!(
        eval_pr(
            "(def x 1)
             (let [{:keys [ns name]} (meta #'x)]
               [(symbol? name) (identical? ns (find-ns 'user)) (= (meta #'x) (meta #'x))])"
        ),
        "[true true true]"
    );
}

#[test]
fn reset_meta_replaces_everything() {
    assert_eq!(
        eval_pr(
            "(def x 1)
             [(do (alter-meta! #'x assoc :k 1) (id #'x))
              (:k (meta #'x))
              (do (reset-meta! #'x {:n 1}) (meta #'x))]"
        ),
        "[[x user] 1 {:n 1}]"
    );
}
