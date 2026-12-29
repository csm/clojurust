//! Native code: a `def` in a function defines the var, and the name of a local
//! function touches no var.

#![cfg(not(target_arch = "wasm32"))]

use std::sync::Arc;
use std::time::{Duration, Instant};

use cljrs_reader::Parser;
use cljrs_runtime::env::env::{Env, GlobalEnv};
use cljrs_runtime::tiered::jit_state::{set_ir_threshold, set_jit_threshold};
use cljrs_value::Value;

struct Session {
    globals: Arc<GlobalEnv>,
    env: Env,
}

impl Session {
    fn eval(&mut self, src: &str) -> Value {
        let forms = Parser::new(src.into(), "<test>".into())
            .parse_all()
            .expect("parse");
        let mut result = Value::Nil;
        for form in &forms {
            result = cljrs_runtime::tiered::eval(form, &mut self.env).expect(src);
        }
        result
    }

    /// Call the function `name` with 1 until it has native code, then once more.
    fn call_native(&mut self, name: &str) -> Value {
        let Some(Value::Fn(f)) = self.globals.lookup_in_ns("user", name) else {
            panic!("{name} is not a function");
        };
        let arity_id = f.get().arities[0].ir_arity_id;
        let call = format!("({name} 1)");
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.globals.jit().get_native_fn(arity_id).is_none() {
            assert!(
                Instant::now() < deadline,
                "{name} never reached native code"
            );
            self.eval(&call);
            std::thread::sleep(Duration::from_millis(1));
        }
        self.eval(&call)
    }
}

#[test]
fn def_defines_a_var_and_a_local_function_does_not() {
    // Process-wide thresholds; this binary contains only this test.
    set_ir_threshold(1);
    set_jit_threshold(3);
    let _mutator = cljrs_gc::register_mutator();
    let runtime = cljrs_runtime::Runtime::builder()
        .execution_mode(cljrs_runtime::ExecutionMode::Tiered)
        .build()
        .expect("runtime");
    cljrs_compiler::jit::install(&runtime);
    let globals = runtime.into_globals();
    let env = Env::new(globals.clone(), "user");
    let mut session = Session { globals, env };

    session.eval(
        "(def down :mine)
         (defn define [n] (def x n))
         (defn letfn-down [n] (letfn [(down [x] (if (pos? x) (down (dec x)) x))] (down n)))
         (defn fn-down [n] ((fn down [x] (if (pos? x) (down (dec x)) x)) n))",
    );

    session.call_native("define");
    assert_eq!(session.eval("(define 7) x"), Value::Long(7));

    let mine = session.eval(":mine");
    for name in ["letfn-down", "fn-down"] {
        assert_eq!(session.call_native(name), Value::Long(0), "{name}");
        assert_eq!(session.eval("down"), mine, "{name}");
    }
}
