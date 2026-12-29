//! `get-method` finds the method that a call would use; `remove-all-methods`
//! empties a multimethod.

use cljrs_reader::Parser;
use cljrs_runtime::env::env::Env;
use cljrs_runtime::env::error::EvalResult;
use cljrs_value::Value;

const SETUP: &str = "
(defmulti area :shape)
(defmethod area :square [m] (* (:side m) (:side m)))
(defmethod area :shape/round [_] :round)
(derive :shape/circle :shape/round)
";

/// The value of the last form of `src`, evaluated after `SETUP`.
fn eval(src: &str) -> EvalResult {
    let globals = cljrs_runtime::Runtime::builder()
        .build()
        .expect("runtime")
        .into_globals();
    let mut env = Env::new(globals, "user");
    let mut parser = Parser::new(format!("{SETUP}{src}"), "<test>".to_string());
    let mut result = Value::Nil;
    for form in parser.parse_all().expect("parse error") {
        result = cljrs_runtime::interp::eval::eval(&form, &mut env)?;
    }
    Ok(result)
}

fn assert_true(src: &str) {
    assert_eq!(eval(src).expect(src), Value::Bool(true), "{src}");
}

#[test]
fn get_method_finds_what_a_call_would_use() {
    assert_true("(= 9 ((get-method area :square) {:side 3}))");
    assert_true("(= :round ((get-method area :shape/circle) {}))");
    assert_true("(identical? (get-method area :shape/circle) (get-method area :shape/round))");
}

#[test]
fn get_method_falls_back_to_the_default_method() {
    assert_true("(nil? (get-method area :line))");
    assert_true("(defmethod area :default [_] 0) (= 0 ((get-method area :line) {}))");
    assert_true(
        "(defmulti kind identity :default ::other)
         (defmethod kind ::other [_] :other)
         (= :other ((get-method kind 1) 1))",
    );
}

#[test]
fn get_method_sees_later_changes() {
    assert_true(
        "(get-method area :shape/circle)
         (defmethod area :shape/circle [_] :circle)
         (and (= :circle ((get-method area :shape/circle) {}))
              (do (remove-method area :shape/circle)
                  (= :round ((get-method area :shape/circle) {}))))",
    );
}

#[test]
fn get_method_reports_an_ambiguous_value() {
    let ambiguous = "
        (defmethod area :shape/flat [_] :flat)
        (derive :shape/circle :shape/flat)";
    let error = eval(&format!("{ambiguous} (get-method area :shape/circle)"))
        .expect_err("no method is preferred");
    assert!(
        format!("{error:?}").contains("neither is preferred"),
        "{error:?}"
    );
    assert_true(&format!(
        "{ambiguous}
         (prefer-method area :shape/flat :shape/round)
         (= :flat ((get-method area :shape/circle) {{}}))"
    ));
}

#[test]
fn remove_all_methods_empties_the_multimethod() {
    assert_true(
        "(prefer-method area :shape/round :square)
         (area {:shape :shape/circle})
         (and (identical? area (remove-all-methods area))
              (= {} (methods area) (prefers area))
              (nil? (get-method area :square))
              (nil? (get-method area :shape/circle)))",
    );
    assert_true(
        "(remove-all-methods area)
         (defmethod area :square [_] :again)
         (= :again (area {:shape :square}))",
    );
}

#[test]
fn both_need_a_multimethod() {
    for src in ["(get-method inc 1)", "(remove-all-methods inc)"] {
        let error = eval(src).expect_err(src);
        assert!(format!("{error:?}").contains("multimethod"), "{error:?}");
    }
}
