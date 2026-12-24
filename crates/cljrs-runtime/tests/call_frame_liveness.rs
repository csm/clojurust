//! #538: consuming a lazy sequence must not pin its consumed prefix through
//! an obsolete reference in `reduce`, tree walking, or owned IR execution,
//! while every reference the program can still observe
//! (a global, a local used later, a closure capture) keeps the head alive.
//!
//! A native `probe` mapper forces two collections (sweeping grants a grace
//! cycle) at elements 2,000 and 6,000 and records the live object count. A
//! bounded consumer shows no growth between the samples; a retaining one
//! grows by roughly two objects per element.
//!
//! Everything runs in one test so live-object counts are not disturbed by
//! other tests sharing the process heap.
#![cfg(not(feature = "no-gc"))]
#![allow(clippy::result_large_err)] // `with_eval_context` returns `EvalError`.

use cljrs_gc::{GcPtr, HEAP};
use cljrs_reader::Parser;
use cljrs_runtime::ExecutionMode;
use cljrs_runtime::env::{callback, env::Env, gc_roots};
use cljrs_value::{Arity, NativeFn, Value};
use std::sync::{Arc, Mutex};

/// Sum of `(range 8000)`.
const SUM: i64 = 31_996_000;
/// Allowed growth for a bounded consumer between the two samples.
const BOUNDED: isize = 500;
/// Minimum growth for a consumer that must retain the 4,000 elements between
/// the samples.
const RETAINED: isize = 3_000;

fn force_gc() {
    callback::with_eval_context(|env| {
        gc_roots::force_collect(env);
        gc_roots::force_collect(env);
        Ok(())
    })
    .unwrap();
}

fn eval(src: &str, env: &mut Env) -> Value {
    let forms = Parser::new(src.into(), "<call-frame-liveness>".into())
        .parse_all()
        .unwrap();
    let mut result = Value::Nil;
    for form in &forms {
        result = cljrs_runtime::tiered::eval(form, env).unwrap_or_else(|e| panic!("{src}: {e:?}"));
    }
    result
}

fn setup(mode: ExecutionMode, samples: &Arc<Mutex<Vec<usize>>>) -> Env {
    let globals = cljrs_runtime::Runtime::builder()
        .execution_mode(mode)
        .build()
        .unwrap()
        .into_globals();
    let record = samples.clone();
    globals.intern(
        "user",
        "probe".into(),
        Value::NativeFunction(GcPtr::new(NativeFn::with_closure(
            "probe",
            Arity::Fixed(1),
            move |args| {
                if let Value::Long(2000 | 6000) = args[0] {
                    force_gc();
                    record.lock().unwrap().push(HEAP.count());
                }
                Ok(args[0].clone())
            },
        ))),
    );
    globals.intern(
        "user",
        "gc-id".into(),
        Value::NativeFunction(GcPtr::new(NativeFn::new(
            "gc-id",
            Arity::Fixed(1),
            |args| {
                force_gc();
                Ok(args[0].clone())
            },
        ))),
    );
    Env::new(globals, "user")
}

/// Evaluate `src`, check its result, and return the live-object growth
/// between the two probe samples.
fn growth(src: &str, expected: i64, env: &mut Env, samples: &Mutex<Vec<usize>>) -> isize {
    samples.lock().unwrap().clear();
    assert_eq!(eval(src, env), Value::Long(expected), "{src}");
    let samples = samples.lock().unwrap();
    assert_eq!(samples.len(), 2, "{src}: probe samples");
    samples[1] as isize - samples[0] as isize
}

/// A chunked source allocates two objects per 32 elements, not two per element:
/// 125 chunks lie between the samples.
const CHUNKED_BOUNDED: isize = 50;
const CHUNKED_RETAINED: isize = 200;

const CHUNKED_BOUNDED_CASES: &[(&str, &str, i64)] = &[
    ("chunked reduce", "(reduce + (map probe (range 8000)))", SUM),
    (
        "chunked loop",
        "(loop [s (map probe (range 8000)) acc 0]
           (if-let [s (seq s)] (recur (next s) (+ acc (first s))) acc))",
        SUM,
    ),
];

const CHUNKED_RETAINED_CASES: &[(&str, &str, i64)] = &[(
    "chunked global head",
    "(def chunked-source (map probe (range 8000))) (reduce + chunked-source)",
    SUM,
)];

const BOUNDED_CASES: &[(&str, &str, i64)] = &[
    (
        "reduce/2",
        "(reduce + (map probe (take 8000 (range))))",
        SUM,
    ),
    (
        "reduce/3",
        "(reduce + 0 (map probe (take 8000 (range))))",
        SUM,
    ),
    (
        "reduce alias",
        "(def my-reduce reduce) (my-reduce + (map probe (take 8000 (range))))",
        SUM,
    ),
    (
        "heap accumulator",
        "(:sum (reduce (fn [m x] (assoc m :sum (+ (:sum m) x)))
                       {:sum 0} (map probe (take 8000 (range)))))",
        SUM,
    ),
    (
        "fn recur",
        "(defn consume-recur [s acc]
           (if-let [s (seq s)] (recur (next s) (+ acc (first s))) acc))
         (consume-recur (map probe (take 8000 (range))) 0)",
        SUM,
    ),
    (
        "final loop",
        "(defn consume-loop [s]
           (loop [s s acc 0]
             (if-let [s (seq s)] (recur (next s) (+ acc (first s))) acc)))
         (consume-loop (map probe (take 8000 (range))))",
        SUM,
    ),
    (
        "top-level loop",
        "(loop [s (map probe (take 8000 (range))) acc 0]
           (if-let [s (seq s)] (recur (next s) (+ acc (first s))) acc))",
        SUM,
    ),
];

const RETAINED_CASES: &[(&str, &str, i64)] = &[
    (
        "global head",
        "(def source (map probe (take 8000 (range)))) (reduce + source)",
        SUM,
    ),
    (
        "local used later",
        "(let [s (map probe (take 8000 (range)))] (+ (reduce + s) (count s)))",
        SUM + 8000,
    ),
    (
        "captured head",
        "(defn hold [s] (fn [] s))
         (let [g (hold (map probe (take 8000 (range))))] (+ (reduce + (g)) (count (g))))",
        SUM + 8000,
    ),
    (
        "param used after a non-final loop",
        "(defn later [s]
           (let [total (loop [s s acc 0]
                         (if-let [s (seq s)] (recur (next s) (+ acc (first s))) acc))]
             (+ total (count s))))
         (later (map probe (take 8000 (range))))",
        SUM + 8000,
    ),
    (
        "param read in finally",
        "(def seen (atom 0))
         (defn fin [s]
           (try (loop [s s acc 0]
                  (if-let [s (seq s)] (recur (next s) (+ acc (first s))) acc))
                (finally (reset! seen (count s)))))
         (+ (fin (map probe (take 8000 (range)))) @seen)",
        SUM + 8000,
    ),
    (
        "captured by a loop initializer",
        "(defn cap [s]
           (loop [f (fn [] s) s s acc 0]
             (if-let [s (seq s)] (recur f (next s) (+ acc (first s))) (+ acc (count (f))))))
         (cap (map probe (take 8000 (range))))",
        SUM + 8000,
    ),
];

/// Behaviour that the ownership changes must not alter.
const SEMANTIC_CASES: &[(&str, &str)] = &[
    ("(reduce + [])", "0"),
    ("(reduce + 5 [])", "5"),
    ("(reduce + nil)", "0"),
    ("(reduce + (map gc-id (range 0)))", "0"),
    ("(reduce + (map gc-id (range 10)))", "45"),
    ("(reduce + 100 (map gc-id (range 10)))", "145"),
    ("(reduce str \"abc\")", "\"abc\""),
    ("(reduce + (vals {:a 1 :b 2}))", "3"),
    (
        "(reduce (fn [a x] (if (= x 3) (reduced :stop) x)) (map gc-id (range 10)))",
        ":stop",
    ),
    // A throw while realizing the input propagates. (Its message is
    // currently re-wrapped by lazy-seq realization, so only check it
    // mentions the original.)
    (
        "(try (reduce + (map (fn [x] (if (= x 3) (throw (ex-info \"boom\" {})) x)) (range 10)))
              (catch :default e (boolean (re-find #\"boom\" (ex-message e)))))",
        "true",
    ),
    (
        "(try (reduce (fn [a x] (throw (ex-info \"step\" {}))) 0 [1])
              (catch :default e (ex-message e)))",
        "\"step\"",
    ),
    ("(try (reduce + 1) (catch :default e :not-seqable))", ":not-seqable"),
    ("(apply reduce + [[1 2 3]])", "6"),
    ("(map reduce [+ *] [[1 2] [3 4]])", "(3 12)"),
    ("(mapv (partial reduce +) [[1 2] [3 4]])", "[3 7]"),
    ("(let [r reduce] (identical? r reduce))", "true"),
    ("(let [v [1 2 3]] [(reduce + v) v])", "[6 [1 2 3]]"),
    // Variadic recur: the replacement values are only rooted by the recur
    // itself while the lazy tail is spread, which collects.
    (
        "(defn vs [acc & xs]
           (if-let [s (seq xs)] (recur (conj acc (first s)) (map gc-id (rest s))) acc))
         (vs [] 1 2 3 4)",
        "[1 2 3 4]",
    ),
    (
        "(defn keep-first [acc & xs]
           (if (seq xs) (recur acc (map gc-id (rest xs))) acc))
         (keep-first (into [] (map gc-id) (range 5)) 1 2 3)",
        "[0 1 2 3 4]",
    ),
    // A final loop only hides the parameters it rebinds.
    (
        "(defn partial-shadow [s n] (loop [s (seq s) acc 0] (if s (recur (next s) (+ acc n)) acc)))
         (partial-shadow (map gc-id [1 2 3]) 10)",
        "30",
    ),
    // Destructured loop bindings are not retired; the param stays usable.
    (
        "(defn destr [p] (loop [[a b] p n 0] (if (< n 2) (recur [b a] (inc n)) [a b])))
         (destr [1 2])",
        "[1 2]",
    ),
    // Closures made before the final loop keep their own reference.
    (
        "(defn early [s] (let [f (fn [] (count s))] (loop [s s] (if (seq s) (recur (next s)) (f)))))
         (early (map gc-id (range 5)))",
        "5",
    ),
    // Initializers still see the outer binding they shadow.
    (
        "(defn init-sees [s] (loop [n (count s) s (seq s)] (if s (recur n (next s)) n)))
         (init-sees [1 2 3])",
        "3",
    ),
];

/// Install independently lowered IR so a tree-walking fallback would throw.
fn install_ir(env: &mut Env, params: &str, body: &str) -> u64 {
    eval(&format!("(defn consume {params} (throw :tree-walk))"), env);
    let Value::Fn(f) = env.lookup("consume").unwrap() else {
        panic!("consume should be a function");
    };
    let arity = &f.get().arities[0];
    let names = arity
        .params
        .iter()
        .chain(&arity.rest_param)
        .cloned()
        .collect::<Vec<_>>();
    let forms = Parser::new(body.into(), "<forced-ir>".into())
        .parse_all()
        .unwrap();
    let ir =
        cljrs_ir::lower::lower_fn_body(Some("consume"), "user", &names, &forms, false).unwrap();
    env.globals
        .ir_cache()
        .store(arity.ir_arity_id, Arc::new(ir));
    arity.ir_arity_id
}

fn check_owned_ir() {
    let samples = Arc::new(Mutex::new(Vec::new()));
    let mut env = setup(ExecutionMode::TieredNoJit, &samples);
    let call = "(consume (map probe (range 8000)))";
    let loop_body = "(loop [s source acc 0]
                       (if (seq s) (recur (next s) (+ acc (first s))) acc))";
    for (params, body, call) in [
        ("[source]", "(reduce + source)", call),
        ("[source]", "(let [r reduce] (r + 0 source))", call),
        ("[]", "(reduce + (map probe (range 8000)))", "(consume)"),
        ("[source]", loop_body, call),
        (
            "[s acc]",
            "(loop [s s acc acc] (if (seq s) (recur (next s) (+ acc (first s))) acc))",
            "(consume (map probe (range 8000)) 0)",
        ),
        ("[& sources]", "(reduce + (first sources))", call),
    ] {
        install_ir(&mut env, params, body);
        let grew = growth(call, SUM, &mut env, &samples);
        assert!(
            grew < CHUNKED_BOUNDED,
            "owned IR {body}: live objects grew by {grew}"
        );
    }

    for (body, expected) in [
        ("(+ (reduce + source) (count source))", SUM + 8000),
        (
            "(let [keep (fn* [] source)]
            (+ (loop [s source acc 0]
                 (if (seq s) (recur (next s) (+ acc (first s))) acc))
               (count (keep))))",
            SUM + 8000,
        ),
    ] {
        install_ir(&mut env, "[source]", body);
        let grew = growth(call, expected, &mut env, &samples);
        assert!(
            grew >= CHUNKED_RETAINED,
            "owned IR lost a live alias in {body}: {grew}"
        );
    }

    install_ir(
        &mut env,
        "[a b n]",
        "(loop [a a b b n n]
           (if (> n 0) (do (probe 2000) (recur b a (- n 1))) [a b]))",
    );
    assert_eq!(
        eval("(consume [1 2] {:x 3} 5)", &mut env).to_string(),
        "[{:x 3} [1 2]]"
    );

    let id = install_ir(&mut env, "[source]", "(do (probe 2000) nil)");
    let mut ir = (*env.globals.ir_cache().get(id).unwrap()).clone();
    let value = cljrs_ir::VarId(ir.next_var);
    ir.next_var += 1;
    let block = ir.blocks.last_mut().unwrap();
    block
        .insts
        .push(cljrs_ir::Inst::LoadLocal(value, "source".into()));
    block.terminator = cljrs_ir::Terminator::Return(value);
    env.globals.ir_cache().store(id, Arc::new(ir));
    assert_eq!(eval("(consume [1 2 3])", &mut env).to_string(), "[1 2 3]");

    install_ir(&mut env, "[]", "(throw {:error [4 5]})");
    assert_eq!(
        eval(
            "(try (try (consume) (finally (probe 2000))) (catch :default e e))",
            &mut env
        )
        .to_string(),
        "{:error [4 5]}"
    );
    install_ir(&mut env, "[]", "{:ok [4 5]}");
    eval("(def payload consume)", &mut env);
    install_ir(&mut env, "[]", "(try (payload) (finally (probe 2000)))");
    assert_eq!(eval("(consume)", &mut env).to_string(), "{:ok [4 5]}");
    assert_eq!(
        eval("(try (payload) (finally (probe 2000)))", &mut env).to_string(),
        "{:ok [4 5]}"
    );

    let id = install_ir(&mut env, "[source]", loop_body);
    assert!(growth(call, SUM, &mut env, &samples) < CHUNKED_BOUNDED);
    let mut ir = (*env.globals.ir_cache().get(id).unwrap()).clone();
    for block in &mut ir.blocks {
        if let cljrs_ir::Terminator::RecurJump { args, .. } = &mut block.terminator {
            // The interpreter uses the incoming phis. A mismatch with the
            // native codegen tuple rejects shared liveness for this snapshot.
            args.clear();
        }
    }
    env.globals.ir_cache().store(id, Arc::new(ir));
    assert!(growth(call, SUM, &mut env, &samples) >= CHUNKED_RETAINED);
}

fn check_tiered_ir() {
    // Tiered mode allows OSR and leaves the pre-call allocation handoff
    // disabled. These cases exercise last-use retirement on its own.
    let samples = Arc::new(Mutex::new(Vec::new()));
    let mut env = setup(ExecutionMode::Tiered, &samples);
    install_ir(
        &mut env,
        "[source]",
        "(loop [s source acc 0] (if (seq s) (recur (next s) (+ acc (first s))) acc))",
    );
    let grew = growth(
        "(consume (map probe (take 8000 (range))))",
        SUM,
        &mut env,
        &samples,
    );
    assert!(
        grew < BOUNDED,
        "Tiered loop retained its consumed prefix: {grew}"
    );

    env.globals.intern(
        "user",
        "heap-count".into(),
        Value::NativeFunction(GcPtr::new(NativeFn::new(
            "heap-count",
            Arity::Fixed(0),
            |_| {
                force_gc();
                Ok(Value::Long(HEAP.count() as i64))
            },
        ))),
    );
    let mut measure = |body: &str| {
        install_ir(&mut env, "[source]", body);
        let Value::Fn(f) = env.lookup("consume").unwrap() else {
            panic!("consume must be a function");
        };
        let alloc = cljrs_gc::push_alloc_frame();
        let items = (0..4000).map(|n| Value::string(format!("item-{n}")));
        let input = Value::Vector(GcPtr::new(cljrs_value::PersistentVector::from_iter(items)));
        alloc.release();
        let Value::Long(count) = env.call_cljrs_fn_owned(f.get(), vec![input]).unwrap() else {
            panic!("expected a heap count");
        };
        count
    };
    let released = measure("(do (nil? source) (heap-count))");
    let retained = measure("(let [count (heap-count)] (nil? source) count)");
    assert!(
        retained - released >= 3500,
        "straight-line last use kept its input live: {released} vs {retained}"
    );

    // Borrowed native callers can still hold the result in plain Rust
    // storage. A returned rest list comes from the retired setup frame.
    install_ir(&mut env, "[& xs]", "xs");
    let Value::Fn(f) = env.lookup("consume").unwrap() else {
        panic!("consume must be a function");
    };
    let result = env
        .call_cljrs_fn(f.get(), &[Value::Long(1), Value::Long(2)])
        .unwrap();
    gc_roots::force_collect(&env);
    gc_roots::force_collect(&env);
    assert_eq!(result.to_string(), "(1 2)");
}

#[test]
fn obsolete_call_frame_references_do_not_pin_lazy_prefixes() {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(|| {
            let _mutator = cljrs_gc::register_mutator();
            check_owned_ir();
            check_tiered_ir();
            for mode in [ExecutionMode::TreeWalk, ExecutionMode::TieredNoJit] {
                let samples = Arc::new(Mutex::new(Vec::new()));
                let mut env = setup(mode, &samples);
                for (name, src, expected) in BOUNDED_CASES {
                    let grew = growth(src, *expected, &mut env, &samples);
                    assert!(
                        grew < BOUNDED,
                        "{mode:?} {name}: live objects grew by {grew} while consuming"
                    );
                }
                for (name, src, expected) in RETAINED_CASES {
                    let grew = growth(src, *expected, &mut env, &samples);
                    assert!(
                        grew >= RETAINED,
                        "{mode:?} {name}: a reachable head must be retained (grew {grew})"
                    );
                }
                for (name, src, expected) in CHUNKED_BOUNDED_CASES {
                    let grew = growth(src, *expected, &mut env, &samples);
                    assert!(
                        grew < CHUNKED_BOUNDED,
                        "{mode:?} {name}: live objects grew by {grew} while consuming"
                    );
                }
                for (name, src, expected) in CHUNKED_RETAINED_CASES {
                    let grew = growth(src, *expected, &mut env, &samples);
                    assert!(
                        grew >= CHUNKED_RETAINED,
                        "{mode:?} {name}: a reachable head must be retained (grew {grew})"
                    );
                }
                for (src, expected) in SEMANTIC_CASES {
                    assert_eq!(eval(src, &mut env).to_string(), *expected, "{mode:?} {src}");
                }
            }
        })
        .unwrap()
        .join()
        .unwrap();
}
