//! Issue #557: native dispatch for functions with many physical arguments.
//!
//! The rest parameter is one physical argument, and a closure's captures are
//! physical arguments too.  Each history is replayed on the tree walker and
//! with the native JIT; `AssertPromoted` proves the native path really ran.

#![cfg(not(target_arch = "wasm32"))]

#[path = "../../cljrs-runtime/tests/history/mod.rs"]
mod history;

use history::*;

use Op::*;
use Want::{Error, Value};

const NATIVE_JIT: Config = Config {
    name: "native-jit",
    mode: cljrs_runtime::ExecutionMode::Tiered,
    background: true,
    reach: Reach::Native,
    setup: |runtime| {
        cljrs_compiler::jit::install(runtime);
    },
};

fn check(history: History) {
    init_thresholds();
    run(history, &[TREE_WALK, NATIVE_JIT]);
}

#[test]
fn fixed_arities_dispatch_natively() {
    check(History {
        name: "many-fixed-args",
        ops: &[
            Eval("(defn f8 [p0 p1 p2 p3 p4 p5 p6 p7] [p0 p1 p2 p3 p4 p5 p6 p7])"),
            Promote("(f8 1 2 3 4 5 6 7 8)"),
            AssertPromoted("f8"),
            Expect("(f8 1 2 3 4 5 6 7 8)", Value("[1 2 3 4 5 6 7 8]")),
            Eval("(defn f9 [p0 p1 p2 p3 p4 p5 p6 p7 p8] [p0 p1 p2 p3 p4 p5 p6 p7 p8])"),
            Promote("(f9 1 2 3 4 5 6 7 8 9)"),
            AssertPromoted("f9"),
            Expect("(f9 1 2 3 4 5 6 7 8 9)", Value("[1 2 3 4 5 6 7 8 9]")),
            Eval(
                "(defn f11 [p0 p1 p2 p3 p4 p5 p6 p7 p8 p9 p10] [p0 p1 p2 p3 p4 p5 p6 p7 p8 p9 p10])",
            ),
            Promote("(f11 1 2 3 4 5 6 7 8 9 10 11)"),
            AssertPromoted("f11"),
            Expect(
                "(f11 1 2 3 4 5 6 7 8 9 10 11)",
                Value("[1 2 3 4 5 6 7 8 9 10 11]"),
            ),
            Eval(
                "(defn f20 [p0 p1 p2 p3 p4 p5 p6 p7 p8 p9 p10 p11 p12 p13 p14 p15 p16 p17 p18 p19] [p0 p1 p2 p3 p4 p5 p6 p7 p8 p9 p10 p11 p12 p13 p14 p15 p16 p17 p18 p19])",
            ),
            Promote("(f20 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20)"),
            AssertPromoted("f20"),
            Expect(
                "(f20 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20)",
                Value("[1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20]"),
            ),
            Expect("(f9 1 2 3 4 5 6 7 8)", Error("arity")),
            Expect("(f9 1 2 3 4 5 6 7 8 9 10)", Error("arity")),
        ],
    });
}

#[test]
fn rest_arities_dispatch_natively() {
    check(History {
        name: "many-args-and-rest",
        ops: &[
            Eval("(defn r7 [p0 p1 p2 p3 p4 p5 p6 & more] [p0 p1 p2 p3 p4 p5 p6 more])"),
            Promote("(r7 1 2 3 4 5 6 7 8 9)"),
            AssertPromoted("r7"),
            Expect("(r7 1 2 3 4 5 6 7 8 9)", Value("[1 2 3 4 5 6 7 (8 9)]")),
            Expect("(r7 1 2 3 4 5 6 7)", Value("[1 2 3 4 5 6 7 nil]")),
            Expect("(r7 1 2 3 4 5 6)", Error("arity")),
            Eval("(defn r8 [p0 p1 p2 p3 p4 p5 p6 p7 & more] [p0 p1 p2 p3 p4 p5 p6 p7 more])"),
            Promote("(r8 1 2 3 4 5 6 7 8 9 10)"),
            AssertPromoted("r8"),
            Expect(
                "(r8 1 2 3 4 5 6 7 8 9 10)",
                Value("[1 2 3 4 5 6 7 8 (9 10)]"),
            ),
            Expect("(r8 1 2 3 4 5 6 7 8)", Value("[1 2 3 4 5 6 7 8 nil]")),
            Expect("(r8 1 2 3 4 5 6 7)", Error("arity")),
            Eval("(defn r9 [p0 p1 p2 p3 p4 p5 p6 p7 p8 & more] [p0 p1 p2 p3 p4 p5 p6 p7 p8 more])"),
            Promote("(r9 1 2 3 4 5 6 7 8 9 10 11)"),
            AssertPromoted("r9"),
            Expect(
                "(r9 1 2 3 4 5 6 7 8 9 10 11)",
                Value("[1 2 3 4 5 6 7 8 9 (10 11)]"),
            ),
            Expect("(r9 1 2 3 4 5 6 7 8 9)", Value("[1 2 3 4 5 6 7 8 9 nil]")),
            Expect("(r9 1 2 3 4 5 6 7 8)", Error("arity")),
            Eval(
                "(defn r20 [p0 p1 p2 p3 p4 p5 p6 p7 p8 p9 p10 p11 p12 p13 p14 p15 p16 p17 p18 p19 & more] [p0 p1 p2 p3 p4 p5 p6 p7 p8 p9 p10 p11 p12 p13 p14 p15 p16 p17 p18 p19 more])",
            ),
            Promote("(r20 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22)"),
            AssertPromoted("r20"),
            Expect(
                "(r20 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22)",
                Value("[1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 (21 22)]"),
            ),
            Expect(
                "(r20 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20)",
                Value("[1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 nil]"),
            ),
            Expect(
                "(r20 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19)",
                Error("arity"),
            ),
        ],
    });
}

#[test]
fn closures_with_many_captures_and_params() {
    check(History {
        name: "many-captures",
        ops: &[
            Eval(
                "(defn make [n] (let [c0 (+ n 0) c1 (+ n 1) c2 (+ n 2) c3 (+ n 3) c4 (+ n 4) c5 (+ n 5) c6 (+ n 6) c7 (+ n 7) c8 (+ n 8) c9 (+ n 9) c10 (+ n 10) c11 (+ n 11) c12 (+ n 12) c13 (+ n 13) c14 (+ n 14) c15 (+ n 15) c16 (+ n 16) c17 (+ n 17) c18 (+ n 18) c19 (+ n 19)] (fn [p0 p1 p2 p3 p4 p5 p6 p7 p8 p9 p10 p11 & more] [c0 c1 c2 c3 c4 c5 c6 c7 c8 c9 c10 c11 c12 c13 c14 c15 c16 c17 c18 c19 p0 p1 p2 p3 p4 p5 p6 p7 p8 p9 p10 p11 more])))",
            ),
            Promote("((make 100) 1 2 3 4 5 6 7 8 9 10 11 12 13)"),
            AssertPromoted("make"),
            Expect(
                "((make 100) 1 2 3 4 5 6 7 8 9 10 11 12 13)",
                Value(
                    "[100 101 102 103 104 105 106 107 108 109 110 111 112 113 114 115 116 117 118 119 1 2 3 4 5 6 7 8 9 10 11 12 (13)]",
                ),
            ),
            Eval(
                "(defn make-multi [n] (let [c0 (+ n 0) c1 (+ n 1) c2 (+ n 2) c3 (+ n 3) c4 (+ n 4) c5 (+ n 5) c6 (+ n 6) c7 (+ n 7) c8 (+ n 8) c9 (+ n 9) c10 (+ n 10) c11 (+ n 11) c12 (+ n 12) c13 (+ n 13) c14 (+ n 14) c15 (+ n 15) c16 (+ n 16) c17 (+ n 17) c18 (+ n 18) c19 (+ n 19)] (fn ([p0 p1 p2 p3 p4 p5 p6 p7 p8 p9] [c0 c1 c2 c3 c4 c5 c6 c7 c8 c9 c10 c11 c12 c13 c14 c15 c16 c17 c18 c19 p0 p1 p2 p3 p4 p5 p6 p7 p8 p9]) ([p0 p1 p2 p3 p4 p5 p6 p7 p8 p9 p10 p11 & more] [(+ c0 c1 c2 c3 c4 c5 c6 c7 c8 c9 c10 c11 c12 c13 c14 c15 c16 c17 c18 c19) p11 more]))))",
            ),
            Promote("((make-multi 100) 1 2 3 4 5 6 7 8 9 10)"),
            AssertPromoted("make-multi"),
            Expect(
                "((make-multi 100) 1 2 3 4 5 6 7 8 9 10)",
                Value(
                    "[100 101 102 103 104 105 106 107 108 109 110 111 112 113 114 115 116 117 118 119 1 2 3 4 5 6 7 8 9 10]",
                ),
            ),
            Expect(
                "((make-multi 100) 1 2 3 4 5 6 7 8 9 10 11 12 13 14)",
                Value("[2190 12 (13 14)]"),
            ),
            Expect("((make-multi 100) 1)", Error("arity")),
        ],
    });
}

/// Functions whose native signature would exceed `MAX_NATIVE_ARITY` are never
/// compiled: they keep running on the IR tier.  This covers both the arity of
/// the function itself and that of a closure it creates.
#[test]
fn above_the_native_maximum_stays_on_the_ir_tier() {
    const N: usize = cljrs_ir::MAX_NATIVE_ARITY + 1;
    let params: String = (0..N).map(|i| format!("p{i} ")).collect();
    let args: String = (0..N).map(|i| format!("{i} ")).collect();
    let lets: String = (0..N).map(|i| format!("c{i} (+ n {i}) ")).collect();
    let caps: String = (0..N).map(|i| format!("c{i} ")).collect();
    let wide = format!("(defn wide [{params}] (+ {params}))");
    let outer = format!("(defn outer [n] (let [{lets}] ((fn [] (+ {caps})))))");
    let call_wide = format!("(wide {args})");
    let sum = (0..N).sum::<usize>().to_string();
    let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };

    check(History {
        name: "above-native-max",
        ops: vec![
            Eval(leak(wide)),
            Eval(leak(outer)),
            Promote(leak(call_wide.clone())),
            Promote("(outer 0)"),
            AssertNotNative("wide"),
            AssertNotNative("outer"),
            Expect(leak(call_wide), Value(leak(sum.clone()))),
            Expect("(outer 0)", Value(leak(sum))),
        ]
        .leak(),
    });
}

/// Exactly `MAX_NATIVE_ARITY` physical arguments still dispatch natively,
/// both as parameters and as captures plus parameters.
#[test]
fn the_native_maximum_dispatches_natively() {
    const N: usize = cljrs_ir::MAX_NATIVE_ARITY;
    let names = |p: &str, n: usize| (0..n).map(|i| format!("{p}{i} ")).collect::<String>();
    let args: String = (0..N).map(|i| format!("{i} ")).collect();
    let lets: String = (0..N - 2).map(|i| format!("c{i} (+ n {i}) ")).collect();
    let wide = format!("(defn wide [{}] (+ {}))", names("p", N), names("p", N));
    // N - 2 captures, one fixed parameter and the rest list.
    let outer = format!(
        "(defn outer [n] (let [{lets}] (fn [x & more] (+ x (count more) {}))))",
        names("c", N - 2)
    );
    let call_wide = format!("(wide {args})");
    let sum = (0..N).sum::<usize>().to_string();
    let closure_sum = ((0..N - 2).sum::<usize>() + 7 + 2).to_string();
    let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };

    check(History {
        name: "at-native-max",
        ops: vec![
            Eval(leak(wide)),
            Eval(leak(outer)),
            Promote(leak(call_wide.clone())),
            Promote("((outer 0) 7 8 9)"),
            AssertPromoted("wide"),
            AssertPromoted("outer"),
            Expect(leak(call_wide), Value(leak(sum))),
            Expect("((outer 0) 7 8 9)", Value(leak(closure_sum))),
        ]
        .leak(),
    });
}
