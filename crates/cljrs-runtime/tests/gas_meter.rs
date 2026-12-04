use cljrs_reader::Parser;
use cljrs_runtime::env::env::Env;
use cljrs_runtime::env::error::EvalError;
use cljrs_value::Value;

fn form(src: &str) -> cljrs_reader::Form {
    Parser::new(src.to_owned(), "<gas-test>".to_owned())
        .parse_all()
        .expect("parse")
        .remove(0)
}

fn env() -> Env {
    Env::new(
        cljrs_runtime::Runtime::builder()
            .execution_mode(cljrs_runtime::ExecutionMode::TreeWalk)
            .eager_clojure_test(true)
            .build()
            .expect("runtime")
            .into_globals(),
        "user",
    )
}

#[test]
fn ordinary_eval_is_unmetered() {
    assert_eq!(
        cljrs_runtime::interp::eval::eval(&form("(+ 1 2)"), &mut env()).unwrap(),
        Value::Long(3)
    );
}

#[test]
fn zero_credits_exhaust_before_evaluation() {
    assert!(matches!(
        cljrs_runtime::interp::eval::eval_with_gas(&form("1"), &mut env(), 0),
        Err(EvalError::GasExhausted)
    ));
}

#[test]
fn recursive_work_exhausts_and_cannot_be_caught() {
    let source = "(try (loop* [x 0] (recur (inc x))) (catch :default e :caught))";
    assert!(matches!(
        cljrs_runtime::interp::eval::eval_with_gas(&form(source), &mut env(), 40),
        Err(EvalError::GasExhausted)
    ));
}

#[test]
fn native_traversals_charge_work_and_leave_scopes_healthy() {
    let mut env = env();
    for source in [
        "(def x (loop [i 25 x [0]] (if (zero? i) x (recur (dec i) [x x]))))",
        "(def y (loop [i 25 x [0]] (if (zero? i) x (recur (dec i) [x x]))))",
        "(def wide (vec (range 300)))",
        "(def arr (int-array (range 300)))",
    ] {
        cljrs_runtime::interp::eval::eval(&form(source), &mut env).unwrap();
    }
    for source in [
        "(hash wide)",
        "(hash x)",
        "(hash arr)",
        "(= x y)",
        "(compare x y)",
    ] {
        let wrapped = format!("(try {source} (catch :default e :caught))");
        assert!(
            matches!(
                cljrs_runtime::interp::eval::eval_with_gas(&form(&wrapped), &mut env, 40),
                Err(EvalError::GasExhausted)
            ),
            "{source}"
        );
        assert_eq!(
            cljrs_runtime::interp::eval::eval(&form("(+ 1 2)"), &mut env).unwrap(),
            Value::Long(3)
        );
    }
    assert!(cljrs_runtime::interp::eval::eval(&form("(hash arr)"), &mut env).is_ok());
    cljrs_runtime::interp::eval::eval(
        &form("(def delayed (lazy-seq (do (hash wide) (list 1))))"),
        &mut env,
    )
    .unwrap();
    assert!(matches!(
        cljrs_runtime::interp::eval::eval_with_gas(
            &form("(try (= delayed [1]) (catch :default e :caught))"),
            &mut env,
            40
        ),
        Err(EvalError::GasExhausted)
    ));
    assert_eq!(
        cljrs_runtime::interp::eval::eval(&form("(= delayed [1])"), &mut env).unwrap(),
        Value::Bool(true)
    );
}

const WIDE_SHARED_VECTOR: &str = "(let [child (vec (range 20))] (vec (repeat 300 child)))";

#[test]
fn cold_same_vector_shortcuts_charge_gas() {
    use cljrs_runtime::interp::eval::{eval, eval_with_gas};

    let mut env = env();
    let setup = form(&format!("(def fresh {WIDE_SHARED_VECTOR})"));
    for (source, expected) in [
        ("(= fresh fresh)", Value::Bool(true)),
        ("(compare fresh fresh)", Value::Long(0)),
    ] {
        eval(&setup, &mut env).unwrap();
        let call = form(source);
        assert!(
            matches!(
                eval_with_gas(&call, &mut env, 20),
                Err(EvalError::GasExhausted)
            ),
            "{source}"
        );
        assert_eq!(eval(&call, &mut env).unwrap(), expected);
    }
}

#[test]
fn interrupt_requested_at_native_checkpoint_stops_traversal() {
    use cljrs_runtime::env::gas::{InterruptFlag, InterruptGuard};
    use cljrs_value::ClojureHash;
    use std::cell::{Cell, RefCell};
    use std::sync::Arc;
    thread_local! {
        static FLAG: RefCell<Option<Arc<InterruptFlag>>> = const { RefCell::new(None) };
        static COMPLETED: Cell<bool> = const { Cell::new(false) };
        static CHARGES: Cell<u64> = const { Cell::new(0) };
    }
    fn signal_then_charge(cost: u64) -> bool {
        assert_eq!(cost, 64, "interrupt must occur inside the traversal");
        assert!(!COMPLETED.with(Cell::get));
        FLAG.with(|flag| flag.borrow().as_ref().unwrap().request());
        cljrs_runtime::env::gas::charge(cost)
    }
    fn assert_interrupted(operation: impl FnOnce()) {
        let flag = Arc::new(InterruptFlag::new(false));
        FLAG.with(|slot| *slot.borrow_mut() = Some(flag.clone()));
        COMPLETED.with(|done| done.set(false));
        {
            let _guard = InterruptGuard::install(flag.clone());
            let result = cljrs_value::realization::with_work(signal_then_charge, || {
                operation();
                COMPLETED.with(|done| done.set(true));
            });
            assert!(matches!(result, Err(cljrs_value::ValueError::GasExhausted)));
            assert!(flag.is_set());
        }
        assert!(cljrs_runtime::env::gas::charge(0));
    }
    fn count(cost: u64) -> bool {
        CHARGES.with(|charges| charges.set(charges.get() + cost));
        true
    }

    let mut env = env();
    let shared = cljrs_runtime::interp::eval::eval(
        &form("(let [child [1 2]] (vec (repeat 200 child)))"),
        &mut env,
    )
    .unwrap();
    let make_graph = form("(loop [i 12 x [0]] (if (zero? i) x (recur (dec i) [x x])))");
    let left = cljrs_runtime::interp::eval::eval(&make_graph, &mut env).unwrap();
    let right = cljrs_runtime::interp::eval::eval(&make_graph, &mut env).unwrap();
    assert_interrupted(|| {
        shared.clojure_hash();
    });
    assert_interrupted(|| {
        assert_eq!(left, right);
    });
    assert_interrupted(|| {
        assert_eq!(
            cljrs_value::try_compare(&left, &right).unwrap(),
            std::cmp::Ordering::Equal
        );
    });

    for compare in [false, true] {
        // Each operation receives its own vector and an initially cold cache.
        let value = cljrs_runtime::interp::eval::eval(&form(WIDE_SHARED_VECTOR), &mut env).unwrap();
        let operation = || {
            if compare {
                assert_eq!(
                    cljrs_value::try_compare(&value, &value).unwrap(),
                    std::cmp::Ordering::Equal
                );
            } else {
                assert!(value.eq(&value));
            }
        };
        // A failed scan must not publish an incomplete result in the cache.
        assert_interrupted(operation);
        assert_interrupted(operation);
        operation();
        CHARGES.with(|charges| charges.set(0));
        cljrs_value::realization::with_work(count, operation).unwrap();
        assert!(
            CHARGES.with(Cell::get) < 64,
            "completed cache should avoid another scan"
        );
    }
}
