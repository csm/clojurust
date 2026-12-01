//! The execution-history matrix (issue #510) with the native JIT attached:
//! [`Op::Promote`](history::Op::Promote) drives each function through
//! background lowering *and* native compilation, settling on both workers,
//! so every history composes rebinding and retained values with published
//! machine code.
//!
//! The histories themselves live in `cljrs-runtime/tests/history/mod.rs`;
//! this binary only adds the configuration that needs `cljrs-compiler`.

#![cfg(not(target_arch = "wasm32"))]

#[path = "../../cljrs-runtime/tests/history/mod.rs"]
mod history;

use history::*;

fn attach_jit(runtime: &cljrs_runtime::Runtime) {
    cljrs_compiler::jit::install(runtime);
}

const NATIVE_JIT: Config = Config {
    name: "native-jit",
    mode: cljrs_runtime::ExecutionMode::Tiered,
    background: true,
    reach: Reach::Native,
    setup: attach_jit,
};

#[test]
fn every_history_with_native_jit() {
    init_thresholds();
    for &h in ALL {
        run(h, &[TREE_WALK, NATIVE_JIT]);
    }
}

/// Issue #520: operations that can fail must preserve their language
/// semantics after native publication, including skipping subsequent effects.
#[test]
fn native_division_and_nth_preserve_results_and_failures() {
    use Op::*;
    use Want::{Error, Value};

    init_thresholds();
    run(
        History {
            name: "native-division-and-nth-errors",
            ops: &[
                Eval("(def effects (atom 0))"),
                Eval("(defn divide [x y] (let [result (/ x y)] (swap! effects inc) result))"),
                Promote("(divide 6 2)"),
                AssertPromoted("divide"),
                Expect("(divide 6 2)", Value("3")),
                Expect("(divide 3 2)", Value("3/2")),
                Expect(
                    "(divide (- -9223372036854775807 1) -1)",
                    Value("9223372036854775808N"),
                ),
                Eval("(defn reciprocal [x] (/ x))"),
                Promote("(reciprocal 2)"),
                AssertPromoted("reciprocal"),
                Expect("(reciprocal 2)", Value("1/2")),
                Eval("(defn divide-three [x y z] (/ x y z))"),
                Promote("(divide-three 8 2 2.0)"),
                AssertPromoted("divide-three"),
                Expect("(divide-three 1 0 2.0)", Value("##Inf")),
                Eval("(defn divide-doubles [x y] (/ x y))"),
                Promote("(divide-doubles 6.0 2.0)"),
                AssertPromoted("divide-doubles"),
                Expect("(divide-doubles 3.0 0.0)", Value("##Inf")),
                Expect("(divide-doubles 0.0 0.0)", Value("##NaN")),
                Eval("(reset! effects 0)"),
                Expect("(divide 3 0)", Error("divide by zero")),
                Expect(
                    "(try (divide 3 0) (catch :default e (ex-message e)))",
                    Value("\"divide by zero\""),
                ),
                Expect("@effects", Value("0")),
                Eval(
                    "(defn strict-nth [xs i] (let [result (nth xs i)] (swap! effects inc) result))",
                ),
                Promote("(strict-nth [10 20] 0)"),
                AssertPromoted("strict-nth"),
                Expect("(strict-nth [10 20] 1)", Value("20")),
                Expect("(strict-nth [nil] 0)", Value("nil")),
                Expect("(strict-nth nil 0)", Value("nil")),
                Eval("(reset! effects 0)"),
                Expect("(strict-nth [10 20] 2)", Error("index out of bounds")),
                Expect("@effects", Value("0")),
                Expect("(strict-nth [10 20] -1)", Error("index out of bounds")),
                Expect("@effects", Value("0")),
                Eval("(defn discard-nth [xs i] (nth xs i) (reset! effects 1))"),
                Promote("(discard-nth [10] 0)"),
                AssertPromoted("discard-nth"),
                Eval("(reset! effects 0)"),
                Expect("(discard-nth [] 0)", Error("index out of bounds")),
                Expect("@effects", Value("0")),
                Eval("(defn lazy-nth [xs i] (nth xs i))"),
                Promote("(lazy-nth (lazy-seq (list 10)) 0)"),
                AssertPromoted("lazy-nth"),
                Expect("(lazy-nth (lazy-seq (list 10)) 0)", Value("10")),
                Expect(
                    r#"(try (lazy-nth (lazy-seq (throw (ex-info "bad item" {:source :lazy}))) 0)
                            (catch :default e (ex-data e)))"#,
                    Value("{:source :lazy}"),
                ),
                Eval("(defn nth-default [xs i] (nth xs i :missing))"),
                Promote("(nth-default [10 20] 0)"),
                AssertPromoted("nth-default"),
                Expect("(nth-default [10 20] 1)", Value("20")),
                Expect("(nth-default [10 20] 2)", Value(":missing")),
                Expect("(nth-default [10 20] -1)", Value(":missing")),
                Eval("(defn destructure [xs] (let [[a b] xs] [a b]))"),
                Promote("(destructure [10 20])"),
                AssertPromoted("destructure"),
                Expect("(destructure [10])", Value("[10 nil]")),
                Expect("(destructure [])", Value("[nil nil]")),
            ],
        },
        &[TREE_WALK, IR_BACKGROUND, NATIVE_JIT],
    );
}
