//! Exercise retirement in a function known to have reached Tier 1.
#![cfg(not(feature = "no-gc"))]
use cljrs_gc::{GcPtr, HEAP};
use cljrs_reader::Parser;
use cljrs_runtime::env::{callback, env::Env, gc_roots};
use cljrs_value::{Arity, NativeFn, Value};
use std::sync::{Arc, Mutex};

fn eval(src: &str, env: &mut Env) -> Value {
    let forms = Parser::new(src.into(), "<ir-retirement>".into())
        .parse_all()
        .unwrap();
    let mut value = Value::Nil;
    for form in forms {
        value = cljrs_runtime::tiered::eval(&form, env).unwrap();
    }
    value
}

#[test]
fn forced_ir_consumption_releases_prefix_and_preserves_owned_head() {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(|| {
            let _mutator = cljrs_gc::register_mutator();
            cljrs_runtime::tiered::force_eager_lowering();
            let globals = cljrs_runtime::Runtime::builder()
                .execution_mode(cljrs_runtime::ExecutionMode::TieredNoJit)
                .build()
                .unwrap()
                .into_globals();
            let samples = Arc::new(Mutex::new(Vec::new()));
            let record = samples.clone();
            globals.intern(
                "user",
                "probe".into(),
                Value::NativeFunction(GcPtr::new(NativeFn::with_closure(
                    "probe",
                    Arity::Fixed(1),
                    move |args| {
                        if let Value::Long(2000 | 6000) = args[0] {
                            callback::with_eval_context(|env| {
                                gc_roots::force_collect(env);
                                gc_roots::force_collect(env);
                                Ok(())
                            })
                            .unwrap();
                            record.lock().unwrap().push(HEAP.count());
                        }
                        Ok(args[0].clone())
                    },
                ))),
            );
            let mut env = Env::new(globals.clone(), "user");
            eval(
                "(defn ir-consume [s acc] (loop [s s acc acc] (if (seq s) (recur (next s) (+ acc (first s))) acc)))",
                &mut env,
            );
            let var = globals.lookup_var_in_ns("user", "ir-consume").unwrap();
            let val = var.get().value.lock().unwrap().clone().unwrap();
            let Value::Fn(f) = val.unwrap_meta() else {
                panic!("expected function")
            };
            let id = f.get().arities[0].ir_arity_id;
            assert!(
                globals.ir_cache().get(id).is_some(),
                "test must exercise IR"
            );
            assert_eq!(
                eval("(ir-consume (map probe (take 8000 (range))) 0)", &mut env),
                Value::Long(31_996_000)
            );
            let growth = {
                let s = samples.lock().unwrap();
                assert_eq!(s.len(), 2);
                s[1] as isize - s[0] as isize
            };
            assert!(growth < 500, "IR retained consumed prefix: {growth}");

            eval(
                "(defn ir-swap [a b] (loop [a a b b once true] (if once (recur b a false) [a b])))",
                &mut env,
            );
            let swap_var = globals.lookup_var_in_ns("user", "ir-swap").unwrap();
            let swap_value = swap_var.get().value.lock().unwrap().clone().unwrap();
            let Value::Fn(swap_fn) = swap_value.unwrap_meta() else {
                panic!("expected function")
            };
            assert!(globals
                .ir_cache()
                .get(swap_fn.get().arities[0].ir_arity_id)
                .is_some());
            assert_eq!(
                eval("(ir-swap 1 2)", &mut env).to_string(),
                "[2 1]"
            );
            // Captures, rest arguments and destructuring still need their
            // parameter registers after the redundant named roots are retired.
            eval("(defn ir-capture [x] (fn [] x))", &mut env);
            let capture_var = globals.lookup_var_in_ns("user", "ir-capture").unwrap();
            let capture_value = capture_var.get().value.lock().unwrap().clone().unwrap();
            let Value::Fn(capture_fn) = capture_value.unwrap_meta() else {
                panic!("expected function")
            };
            assert!(globals.ir_cache().get(capture_fn.get().arities[0].ir_arity_id).is_some(), "capture test must exercise IR");
            assert_eq!(eval("((ir-capture 42))", &mut env), Value::Long(42));
            assert_eq!(eval("(defn ir-arguments [[a b] & more] [a b (first more)]) (ir-arguments [1 2] 3)", &mut env).to_string(), "[1 2 3]");

            let arguments_var = globals.lookup_var_in_ns("user", "ir-arguments").unwrap();
            let arguments_value = arguments_var.get().value.lock().unwrap().clone().unwrap();
            let Value::Fn(arguments_fn) = arguments_value.unwrap_meta() else {
                panic!("expected function")
            };
            assert!(globals.ir_cache().get(arguments_fn.get().arities[0].ir_arity_id).is_some(), "argument test must exercise IR");

            eval("(defn ir-throw [x] (throw x))", &mut env);
            let throw_var = globals.lookup_var_in_ns("user", "ir-throw").unwrap();
            let throw_value = throw_var.get().value.lock().unwrap().clone().unwrap();
            let Value::Fn(throw_fn) = throw_value.unwrap_meta() else {
                panic!("expected function")
            };
            assert!(globals.ir_cache().get(throw_fn.get().arities[0].ir_arity_id).is_some(), "throw test must exercise IR");
            assert_eq!(eval("(try (ir-throw :problem) (catch :default e e))", &mut env).to_string(), ":problem");

            samples.lock().unwrap().clear();
            assert_eq!(
                eval(
                    "(def held (map probe (take 8000 (range)))) (ir-consume held 0)",
                    &mut env
                ),
                Value::Long(31_996_000)
            );
            let growth = {
                let s = samples.lock().unwrap();
                assert_eq!(s.len(), 2);
                s[1] as isize - s[0] as isize
            };
            assert!(
                growth >= 3000,
                "global head should stay live: {growth}"
            );
        })
        .unwrap()
        .join()
        .unwrap();
}
