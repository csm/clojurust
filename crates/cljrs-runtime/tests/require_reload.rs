//! `require` with `:reload`, and `*ns*` after a load that fails.

use cljrs_reader::Parser;
use cljrs_runtime::env::env::Env;
use cljrs_runtime::env::error::EvalResult;
use cljrs_value::Value;

/// A source directory with one library, `demo.lib`.
struct Project {
    dir: tempfile::TempDir,
    env: Env,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("demo")).unwrap();
        let globals = cljrs_runtime::Runtime::builder()
            .source_paths(vec![dir.path().into()])
            .build()
            .expect("runtime")
            .into_globals();
        Self {
            dir,
            env: Env::new(globals, "user"),
        }
    }

    fn write_lib(&self, src: &str) {
        std::fs::write(self.dir.path().join("demo/lib.cljc"), src).unwrap();
    }

    fn eval(&mut self, src: &str) -> EvalResult {
        let mut parser = Parser::new(src.to_string(), "<test>".to_string());
        let mut result = Value::Nil;
        for form in parser.parse_all().expect("parse error") {
            result = cljrs_runtime::interp::eval::eval(&form, &mut self.env)?;
        }
        Ok(result)
    }

    fn eval_error(&mut self, src: &str) -> String {
        format!("{:?}", self.eval(src).expect_err(src))
    }
}

#[test]
fn reload_evaluates_the_source_again() {
    let mut p = Project::new();
    p.write_lib("(ns demo.lib) (def answer 1)");
    p.eval("(require '[demo.lib :as l])").unwrap();

    p.write_lib("(ns demo.lib) (def answer 2)");
    let plain = p.eval("(require '[demo.lib :as l]) l/answer").unwrap();
    assert_eq!(plain, Value::Long(1));

    let reloaded = p.eval("(require '[demo.lib :as l] :reload) l/answer");
    assert_eq!(reloaded.unwrap(), Value::Long(2));

    p.write_lib("(ns demo.lib) (def answer 3)");
    let in_ns = p.eval("(ns other (:require :reload [demo.lib :as l] :verbose)) l/answer");
    assert_eq!(in_ns.unwrap(), Value::Long(3));
}

#[test]
fn reload_loads_a_new_library() {
    let mut p = Project::new();
    p.write_lib("(ns demo.lib) (def answer 1)");
    let answer = p.eval("(require 'demo.lib :reload) demo.lib/answer");
    assert_eq!(answer.unwrap(), Value::Long(1));
}

#[test]
fn a_namespace_from_rust_has_nothing_to_reload() {
    let mut p = Project::new();
    p.eval("(require 'clojure.core :reload)").unwrap();
    assert_eq!(p.eval("(inc 1)").unwrap(), Value::Long(2));
}

#[test]
fn an_unknown_flag_is_an_error() {
    let mut p = Project::new();
    p.write_lib("(ns demo.lib)");
    for src in [
        "(require 'demo.lib :reload-all)",
        "(ns other (:require [demo.lib] :reload-all))",
    ] {
        let message = p.eval_error(src);
        assert!(
            message.contains("require: unsupported option :reload-all"),
            "{message}"
        );
    }
}

#[test]
fn a_failed_load_keeps_the_current_namespace() {
    let mut p = Project::new();
    for broken in [
        "(ns demo.lib) (throw (ex-info \"broken\" {}))",
        "(ns demo.lib) (def",
    ] {
        p.write_lib(broken);
        p.eval_error("(require 'demo.lib)");
        let current = p.eval("(str (ns-name *ns*))").unwrap();
        assert_eq!(current, Value::string("user"), "{broken}");
    }

    p.write_lib("(ns demo.lib) (def answer 1)");
    let answer = p.eval("(require 'demo.lib) demo.lib/answer");
    assert_eq!(answer.unwrap(), Value::Long(1));
}

#[test]
fn a_failed_reload_keeps_the_library_loaded() {
    let mut p = Project::new();
    p.write_lib("(ns demo.lib) (def answer 1)");
    p.eval("(require 'demo.lib)").unwrap();

    p.write_lib("(ns demo.lib) (def answer 2) (throw (ex-info \"broken\" {}))");
    p.eval_error("(require 'demo.lib :reload)");
    let answer = p.eval("(require 'demo.lib) demo.lib/answer");
    assert_eq!(answer.unwrap(), Value::Long(2));
}
