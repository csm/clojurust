//! `load-string` and `load-file` evaluate source as top-level forms and leave
//! the namespace of the caller alone.

use cljrs_reader::Parser;
use cljrs_runtime::env::env::Env;
use cljrs_runtime::env::error::EvalResult;
use cljrs_value::Value;

fn eval(src: &str) -> EvalResult {
    let globals = cljrs_runtime::Runtime::builder()
        .build()
        .expect("runtime")
        .into_globals();
    let mut env = Env::new(globals, "user");
    let mut parser = Parser::new(src.to_string(), "<test>".to_string());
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
fn load_string_returns_the_last_value() {
    assert_true("(= 3 (load-string \"(def a 1) (def b 2) (+ a b)\"))");
    assert_true("(nil? (load-string \"\"))");
    assert_true("(= [1 2] (mapv load-string [\"1\" \"(inc 1)\"]))");
}

#[test]
fn load_string_keeps_the_namespace_of_the_caller() {
    assert_true(
        "(load-string \"(ns lib) (def x 1)\")
         (def y 2)
         (and (= 'user (ns-name *ns*)) (= 1 lib/x) (= 2 user/y))",
    );
    assert_true(
        "(try (load-string \"(ns lib) (throw (ex-info \\\"broken\\\" {}))\") (catch :default _ nil))
         (= 'user (ns-name *ns*))",
    );
}

#[test]
fn load_string_works_in_the_current_namespace() {
    assert_true(
        "(ns lib)
         (defn load-it [s] (load-string s))
         (ns user)
         (lib/load-it \"(def x 1)\")
         (= 1 user/x)",
    );
    assert_true("(= :global (do (def x :global) (let [x :local] (load-string \"x\"))))");
}

#[test]
fn load_string_reports_bad_source() {
    let read = format!("{:?}", eval("(load-string \"(+ 1\")").expect_err("read"));
    assert!(read.contains("unclosed list"), "{read}");
    let kind = format!("{:?}", eval("(load-string 'x)").expect_err("symbol"));
    assert!(kind.contains("expected string, got symbol"), "{kind}");
}

#[test]
fn load_file_keeps_the_namespace_of_the_caller() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("script.cljrs");
    std::fs::write(&path, "(ns script) (def x 1) :done").unwrap();
    // `{:?}` escapes the backslashes of a Windows path.
    let path = format!("{:?}", path.display().to_string());
    assert_true(&format!(
        "(def loaded (load-file {path}))
         (and (= :done loaded) (= 'user (ns-name *ns*)) (= 1 script/x))"
    ));
}
