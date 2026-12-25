//! An owned IR call can park inside a consuming native without losing its
//! live registers or the native's rooted cursor and accumulator.
#![cfg(all(not(target_arch = "wasm32"), not(feature = "no-gc")))]

use std::time::Duration;

use cljrs_reader::Parser;
use cljrs_runtime::env::{env::Env, gc_roots};
use cljrs_runtime::{ExecutionMode, Runtime, tiered};
use cljrs_value::Value;

#[test]
fn owned_ir_and_reduce_keep_live_values_across_parking() {
    let globals = Runtime::builder()
        .execution_mode(ExecutionMode::TieredNoJit)
        .build()
        .unwrap()
        .into_globals();
    cljrs_async::init(&globals);
    tiered::force_eager_lowering();
    let mut env = Env::new(globals.clone(), "user");
    let forms = Parser::new(
        "(def ready (promise))
         (def gate (promise))
         (defn step [acc x]
           (if (= x 2000) (do (deliver ready true) @gate))
           (assoc acc :last x :sum (+ (get acc :sum 0) x)))
         (defn consume [source]
           (let [marker {:retained [4 2]}
                 acc (reduce step {} source)]
             [(:last acc) (:sum acc) marker]))
         (consume (map identity (range 4000)))"
            .into(),
        "<owned-ir-parking>".into(),
    )
    .parse_all()
    .unwrap();
    let (call, defs) = forms.split_last().unwrap();
    let call = call.clone();
    for form in defs {
        tiered::eval(form, &mut env).unwrap();
    }
    let Value::Fn(consume) = env.lookup("consume").unwrap() else {
        panic!("consume should be a function");
    };
    let ir = globals
        .ir_cache()
        .get(consume.get().arities[0].ir_arity_id)
        .expect("consume lowered to IR");
    assert!(!ir.is_async);
    let Value::Promise(ready) = env.lookup("ready").unwrap() else {
        panic!("ready should be a promise");
    };
    let Value::Promise(gate) = env.lookup("gate").unwrap() else {
        panic!("gate should be a promise");
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&rt, async {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut worker_env = Env::new(globals, "user");
            let worker = tokio::task::spawn_local(async move {
                cljrs_async::fiber::eval_form_unrooted(&call, &mut worker_env)
                    .await
                    .unwrap()
                    .to_string()
            });
            while !ready.get().is_realized() {
                tokio::task::yield_now().await;
            }
            // The worker publishes readiness just before parking at @gate.
            for _ in 0..3 {
                gc_roots::force_collect(&env);
            }
            gate.get().deliver(Value::Bool(true));
            assert_eq!(worker.await.unwrap(), "[3999 7998000 {:retained [4 2]}]");
        })
        .await
        .expect("parked IR call timed out");
    });
}
