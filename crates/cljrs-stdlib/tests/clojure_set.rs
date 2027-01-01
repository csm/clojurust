//! `clojure.set` against the answers of Clojure 1.12.

use cljrs_reader::Parser;
use cljrs_runtime::tiered::{Env, eval};
use cljrs_runtime::{ExecutionMode, Runtime};
use cljrs_value::Value;

fn run(src: &str, env: &mut Env) -> Value {
    let mut parser = Parser::new(src.to_string(), "<test>".to_string());
    let mut result = Value::Nil;
    for form in parser.parse_all().expect("parse error") {
        result = eval(&form, env).unwrap_or_else(|e| panic!("{src}: {e:?}"));
    }
    result
}

/// Each case is a form and a form for the value it must have.
fn assert_results(cases: &[(&str, &str)]) {
    let runtime = Runtime::builder()
        .execution_mode(ExecutionMode::Tiered)
        .build()
        .expect("runtime");
    cljrs_stdlib::install(&runtime);
    let mut env = Env::new(runtime.globals().clone(), "user");
    run("(require '[clojure.set :as s])", &mut env);
    for (form, expected) in cases {
        let expected = run(expected, &mut env);
        assert_eq!(run(form, &mut env), expected, "{form}");
    }
}

#[test]
fn nil_is_the_empty_set() {
    assert_results(&[
        ("(s/union)", "#{}"),
        ("(s/union nil)", "nil"),
        ("(s/union nil #{1})", "#{1}"),
        ("(s/union #{1} nil #{2})", "#{1 2}"),
        ("(s/intersection #{1} nil)", "nil"),
        ("(s/difference #{1 2} nil #{2})", "#{1}"),
        ("(s/difference nil #{2})", "nil"),
        ("(s/subset? nil #{1})", "true"),
        ("(s/subset? #{1} nil)", "false"),
        ("(s/superset? #{1} nil)", "true"),
        ("(s/map-invert nil)", "{}"),
    ]);
}

#[test]
fn results_keep_the_type_and_metadata_of_a_set() {
    assert_results(&[
        ("(seq (s/union (sorted-set 5 1 3) #{4 2}))", "[1 2 3 4 5]"),
        ("(seq (s/union #{4 2} (sorted-set 5 1 3)))", "[1 2 3 4 5]"),
        ("(seq (s/intersection (sorted-set 5 1) #{5 1 2}))", "[1 5]"),
        ("(seq (s/difference (sorted-set 5 1 3) #{3}))", "[1 5]"),
        ("(sorted? (s/difference (sorted-set 1) #{1}))", "true"),
        ("(s/union ^:a #{1 2} ^:b #{2 3})", "#{1 2 3}"),
        ("(meta (s/union ^:a #{1 2} ^:b #{3}))", "{:a true}"),
        ("(meta (s/intersection ^:a #{1 2} ^:b #{2}))", "{:b true}"),
        ("(meta (s/difference ^:a #{1 2} ^:b #{2}))", "{:a true}"),
        ("(s/subset? ^:a #{1} ^:b #{1 2})", "true"),
        ("(s/map-invert ^:a {:k 1})", "{1 :k}"),
    ]);
}

#[test]
fn arguments_do_not_change() {
    assert_results(&[(
        "(let [a #{1 2 3} b (sorted-set 2 3 4)]
           [(s/union a b) (s/union b #{9}) (s/intersection a b)
            (s/difference a b) (s/difference b a) a b])",
        "[#{1 2 3 4} #{2 3 4 9} #{2 3} #{1} #{4} #{1 2 3} #{2 3 4}]",
    )]);
}

#[test]
fn relations() {
    assert_results(&[
        ("(s/select odd? #{1 2 3})", "#{1 3}"),
        ("(s/select odd? nil)", "nil"),
        ("(s/rename-keys {:a 1 :b 2} {:a :b :b :a})", "{:b 1 :a 2}"),
        ("(s/rename-keys {:a 1 :b 2} {:a :c :z :y})", "{:c 1 :b 2}"),
        ("(s/rename-keys {:a nil} {:a :b})", "{:b nil}"),
        ("(s/rename-keys {:a 1} nil)", "{:a 1}"),
        ("(s/project #{{:a 1 :b 1} {:a 1 :b 2}} [:a])", "#{{:a 1}}"),
        ("(s/rename #{{:a 1 :b 1}} {:a :c})", "#{{:c 1 :b 1}}"),
        ("(meta (s/rename ^:m #{{:a 1}} {:a :c}))", "{:m true}"),
        (
            "(s/index #{{:a 1 :b 1} {:a 1 :b 2} {:b 3}} [:a])",
            "{{:a 1} #{{:a 1 :b 1} {:a 1 :b 2}} {} #{{:b 3}}}",
        ),
    ]);
}

#[test]
fn join() {
    assert_results(&[
        (
            "(s/join #{{:id 1 :n :x} {:id 2 :n :y}}
                     #{{:id 1 :v 5} {:id 1 :v 6} {:id 3 :v 7}})",
            "#{{:id 1 :n :x :v 5} {:id 1 :n :x :v 6}}",
        ),
        (
            "(s/join #{{:id 1 :n :x} {:id 2 :n :y}} #{{:ref 1 :v 5}} {:id :ref})",
            "#{{:id 1 :n :x :ref 1 :v 5}}",
        ),
        (
            "(s/join #{{:ref 1 :v 5}} #{{:id 1 :n :x} {:id 2 :n :y}} {:ref :id})",
            "#{{:id 1 :n :x :ref 1 :v 5}}",
        ),
        (
            "(s/join #{{:a 1} {:a 2}} #{{:b 1}})",
            "#{{:a 1 :b 1} {:a 2 :b 1}}",
        ),
        ("(s/join #{{:a 1}} #{})", "#{}"),
    ]);
}
