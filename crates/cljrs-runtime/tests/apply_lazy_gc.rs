//! #557: `apply` walks its final argument only as far as arity selection needs,
//! and each step runs Clojure code that can collect. The arguments taken so far
//! and the rest of the seq must stay rooted across those collections.
#![cfg(not(feature = "no-gc"))]
#![allow(clippy::result_large_err)] // `with_eval_context` returns `EvalError`.

use cljrs_gc::GcPtr;
use cljrs_reader::Parser;
use cljrs_runtime::env::{callback, env::Env, gc_roots};
use cljrs_value::{Arity, NativeFn, Value};

#[test]
fn lazy_apply_survives_collection_between_elements() {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(|| {
            let _mutator = cljrs_gc::register_mutator();
            let globals = cljrs_runtime::Runtime::builder()
                .execution_mode(cljrs_runtime::ExecutionMode::TreeWalk)
                .build()
                .unwrap()
                .into_globals();
            globals.intern(
                "user",
                "gc-id".into(),
                Value::NativeFunction(GcPtr::new(NativeFn::new(
                    "gc-id",
                    Arity::Fixed(1),
                    |args| {
                        callback::with_eval_context(|env| {
                            // Sweeping grants a grace cycle; collect twice so
                            // an unrooted value cannot survive by accident.
                            gc_roots::force_collect(env);
                            gc_roots::force_collect(env);
                            Ok(())
                        })
                        .unwrap();
                        Ok(args[0].clone())
                    },
                ))),
            );
            let mut env = Env::new(globals, "user");
            let eval = |source: &str, env: &mut Env| {
                let mut result = Value::Nil;
                for form in Parser::new(source.into(), "<apply-lazy-gc>".into())
                    .parse_all()
                    .unwrap()
                {
                    result = cljrs_runtime::tiered::eval(&form, env).unwrap();
                }
                result
            };
            // Each element is a fresh string, reachable only through the seq.
            eval(
                r#"(defn src [i] (lazy-seq (cons (gc-id (str "e" i)) (src (inc i)))))
                   (defn after [n] (lazy-seq (gc-id (src n))))
                   (defmulti mm (fn [a & _] a))
                   (defmethod mm :default [a b & r] [a b (first r)])
                   (defprotocol P (pm [this a]))
                   (extend-type String P (pm [this a] [this a]))"#,
                &mut env,
            );
            for source in [
                r#"(= ["p" "e0" "e1" "e2"]
                      (apply (fn [a b c & r] [a b c (first r)]) (str "p") (src 0)))"#,
                r#"(= ["e0" "e1" "e2"]
                      (apply (fn ([a] a) ([a b c & r] [a b c])) (src 0)))"#,
                r#"(= ["x" "e0" "e1"]
                      (vec (take 3 (apply concat [(str "x")] (map vector (after 0))))))"#,
                r#"(= ["e0" "e1" "e2"] (apply mm (src 0)))"#,
                r#"(= ["p" "e0"] (apply pm (str "p") (take 1 (src 0))))"#,
                r#"(= ["e0" "e1"] (apply apply (fn [a b & _] [a b]) [(src 0)]))"#,
                r#"(= ["e0" "e1" "e2"] (let [[a b & r] (after 0)] [a b (first r)]))"#,
                r#"(= "e0e1e2" (apply str (take 3 (src 0))))"#,
            ] {
                assert_eq!(eval(source, &mut env), Value::Bool(true), "{source}");
            }
        })
        .unwrap()
        .join()
        .unwrap();
}
