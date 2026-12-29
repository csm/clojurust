//! `get-in` looks into whatever `get` does, and `assoc-in` changes whatever
//! `assoc` does.
//!
//! Every expected value is the one that Clojure 1.12 gives. Each row runs as a
//! top-level form and in a function that is hot enough to run from IR.

use cljrs_reader::Parser;
use cljrs_runtime::env::env::Env;
use cljrs_value::Value;

fn user_env() -> Env {
    // Process-wide, and harmless to the rows that run at the top level.
    cljrs_runtime::tiered::force_eager_lowering();
    let globals = cljrs_runtime::Runtime::builder()
        .execution_mode(cljrs_runtime::ExecutionMode::TieredNoJit)
        .build()
        .expect("runtime")
        .into_globals();
    let mut env = Env::new(globals, "user");
    eval("(defrecord R [a b]) (def r (->R 1 2))", &mut env);
    env
}

fn eval(src: &str, env: &mut Env) -> String {
    let mut parser = Parser::new(src.to_string(), "<test>".to_string());
    let mut result = Value::Nil;
    for form in parser.parse_all().expect("parse") {
        result = match cljrs_runtime::interp::eval::eval(&form, env) {
            Ok(value) => value,
            Err(error) => return format!("error: {error}"),
        };
    }
    match result {
        Value::Str(s) => s.get().clone(),
        other => other.type_name().to_string(),
    }
}

/// Check `(pr-str form)` for each row in both tiers, where `error` stands for
/// any exception.
fn check(rows: &[(&str, &str)]) {
    let mut env = user_env();
    for (form, expected) in rows {
        let form = format!("(try {form} (catch Throwable _ 'error))");
        assert_eq!(
            eval(&format!("(pr-str {form})"), &mut env),
            *expected,
            "{form}"
        );
        let hot = format!("(defn f [r] {form}) (dotimes [_ 200] (f r)) (pr-str (f r))");
        assert_eq!(eval(&hot, &mut env), *expected, "{form} in a hot function");
    }
}

#[test]
fn get_in_gives_the_default_only_for_a_miss() {
    check(&[
        ("(get-in nil [:a])", "nil"),
        ("(get-in nil [:a] :d)", ":d"),
        ("(get-in nil [] :d)", "nil"),
        ("(get-in {:a nil} [:a] :d)", "nil"),
        ("(get-in {:a false} [:a] :d)", "false"),
        ("(get-in {:a nil} [:a :b] :d)", ":d"),
        ("(get-in {:a 1} [:b] :d)", ":d"),
        ("(get-in {:a 1} [:a :b] :d)", ":d"),
        ("(get-in {:a {}} [:a :b] :d)", ":d"),
        ("(get-in {:a \"\"} [:a] :d)", "\"\""),
        ("(get-in {:a 1} [] :d)", "{:a 1}"),
        ("(get-in {:a 1} nil :d)", "{:a 1}"),
        ("(get-in {:a 1} :a)", "error"),
    ]);
}

#[test]
fn get_in_looks_into_every_associative_value() {
    check(&[
        ("(get-in {:a [{:b 1}]} [:a 0 :b])", "1"),
        ("(get-in {:a 1} '(:a))", "1"),
        ("(get-in [\"ab\"] [0 1])", "\\b"),
        ("(get-in {:a #{:x}} [:a :x])", ":x"),
        ("(get-in {:r r} [:r :a])", "1"),
        ("(get-in {:r r} [:r :zz] :d)", ":d"),
        (
            "(get-in (with-meta {:a (with-meta {:b 1} {})} {}) [:a :b])",
            "1",
        ),
    ]);
}

#[test]
fn assoc_in_keeps_the_collection_at_each_level() {
    check(&[
        ("(assoc-in [{:a 1}] [0 :a] 2)", "[{:a 2}]"),
        ("(assoc-in {:a [1 2]} [:a 1] 5)", "{:a [1 5]}"),
        ("(assoc-in [1] [1] 2)", "[1 2]"),
        ("(assoc-in {:r r} [:r :a] 5)", "{:r #user.R{:a 5, :b 2}}"),
        ("(update-in [{:a 1}] [0 :a] inc)", "[{:a 2}]"),
        (
            "(meta (assoc-in (with-meta {:a 1} {:k 1}) [:b] 1))",
            "{:k 1}",
        ),
    ]);
}

#[test]
fn assoc_in_makes_a_map_only_where_there_is_nothing() {
    check(&[
        ("(assoc-in nil [:a :b] 1)", "{:a {:b 1}}"),
        ("(assoc-in {} [:a 0] 1)", "{:a {0 1}}"),
        ("(assoc-in {:a nil} [:a :b] 1)", "{:a {:b 1}}"),
        ("(assoc-in {:a 1} [] 2)", "{:a 1, nil 2}"),
        ("(assoc-in {:a 1} nil 2)", "{:a 1, nil 2}"),
        ("(assoc-in {:a 1} [:a :b] 1)", "error"),
        ("(assoc-in [1] [5] 2)", "error"),
        ("(assoc-in #{1} [1] 2)", "error"),
        ("(assoc-in \"ab\" [0] 1)", "error"),
    ]);
}
