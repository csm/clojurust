//! Issue #557: a namespace alias resolves in the *defining* namespace of the
//! function that mentions it, on every tier.
//!
//! Each history is replayed on the tree walker and with the native JIT.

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
fn alias_in_top_level_fn() {
    check(History {
        name: "alias-top",
        ops: &[
            Eval("(ns al-top.lib) (defn tag [x] [:lib x]) (def ^:dynamic *d* 1)"),
            Eval("(ns al-top.other) (defn tag [x] [:other x])"),
            Eval("(ns al-top.main) (alias 's 'al-top.lib)"),
            Eval("(defn f [x] (s/tag x))"),
            Promote("(f 1)"),
            AssertPromoted("f"),
            Expect("(f 2)", Value("[:lib 2]")),
        ],
    });
}

#[test]
fn alias_in_nested_and_mapped_fns() {
    check(History {
        name: "alias-nested",
        ops: &[
            Eval("(ns al-nest.lib) (defn tag [x] [:lib x]) (def ^:dynamic *d* 1)"),
            Eval("(ns al-nest.other) (defn tag [x] [:other x])"),
            Eval("(ns al-nest.main) (alias 's 'al-nest.lib)"),
            Eval("(defn f [xs] (map (fn [x] (s/tag x)) xs))"),
            Eval("(defn g [xs] (mapv (fn [x] ((fn [y] (s/tag y)) x)) xs))"),
            Promote("(doall (f [1]))"),
            Promote("(g [1])"),
            AssertPromoted("f"),
            AssertPromoted("g"),
            Expect("(doall (f [2]))", Value("([:lib 2])")),
            Expect("(g [3])", Value("[[:lib 3]]")),
        ],
    });
}

#[test]
fn aliased_var_refs() {
    check(History {
        name: "alias-var",
        ops: &[
            Eval("(ns al-var.lib) (defn tag [x] [:lib x]) (def ^:dynamic *d* 1)"),
            Eval("(ns al-var.other) (defn tag [x] [:other x])"),
            Eval("(ns al-var.main) (alias 's 'al-var.lib)"),
            Eval("(defn f [] (mapv (fn [_] #'s/tag) [1]))"),
            Eval("(defn h [] (mapv (fn [_] (var s/tag)) [1]))"),
            Eval("(defn b [] (mapv (fn [_] (binding [s/*d* 2] s/*d*)) [1]))"),
            Promote("(f)"),
            Promote("(h)"),
            Promote("(b)"),
            AssertPromoted("f"),
            AssertPromoted("h"),
            AssertPromoted("b"),
            Expect("((first (f)) 1)", Value("[:lib 1]")),
            Expect("((first (h)) 1)", Value("[:lib 1]")),
            Expect("(b)", Value("[2]")),
        ],
    });
}

/// The caller binds the same alias to a different namespace.
#[test]
fn alias_follows_the_defining_namespace() {
    check(History {
        name: "alias-caller",
        ops: &[
            Eval("(ns al-call.lib) (defn tag [x] [:lib x]) (def ^:dynamic *d* 1)"),
            Eval("(ns al-call.other) (defn tag [x] [:other x])"),
            Eval("(ns al-call.main) (alias 's 'al-call.lib)"),
            Eval("(defn maker [] (fn [x] (s/tag x)))"),
            Eval("(defn direct [x] (s/tag x))"),
            Eval("(defn mapped [xs] (map (fn [x] (s/tag x)) xs))"),
            Eval("(ns al-call.user) (alias 'm 'al-call.main) (alias 's 'al-call.other)"),
            Eval("(defn call [] [(m/direct 1) (doall (m/mapped [2])) ((m/maker) 3) (s/tag 4)])"),
            Promote("(call)"),
            AssertPromoted("call"),
            AssertPromoted("m/direct"),
            AssertPromoted("m/maker"),
            AssertPromoted("m/mapped"),
            Expect("(call)", Value("[[:lib 1] ([:lib 2]) [:lib 3] [:other 4]]")),
        ],
    });
}

#[test]
fn alias_beside_a_local_of_the_same_name() {
    check(History {
        name: "alias-local",
        ops: &[
            Eval("(ns al-loc.lib) (defn tag [x] [:lib x]) (def ^:dynamic *d* 1)"),
            Eval("(ns al-loc.other) (defn tag [x] [:other x])"),
            Eval("(ns al-loc.main) (alias 's 'al-loc.lib)"),
            Eval("(defn f [s] (mapv (fn [x] [s (s/tag x)]) [s]))"),
            Promote("(f 1)"),
            AssertPromoted("f"),
            Expect("(f 2)", Value("[[2 [:lib 2]]]")),
        ],
    });
}

/// The branch naming a missing var first runs after native publication.
#[test]
fn unresolved_vars_are_errors() {
    check(History {
        name: "alias-missing",
        ops: &[
            Eval("(ns al-miss.lib) (defn tag [x] [:lib x]) (def ^:dynamic *d* 1)"),
            Eval("(ns al-miss.other) (defn tag [x] [:other x])"),
            Eval("(ns al-miss.main) (alias 's 'al-miss.lib)"),
            Eval("(defn f [call?] (mapv (fn [c] (if c (s/nope 1) :skip)) [call?]))"),
            Eval("(defn g [call?] (mapv (fn [c] (if c (s/nope) :skip)) [call?]))"),
            Eval("(defn v [call?] (mapv (fn [c] (if c #'s/nope :skip)) [call?]))"),
            Eval("(defn q [call?] (mapv (fn [c] (if c no.such.ns/thing :skip)) [call?]))"),
            Promote("(f false)"),
            Promote("(g false)"),
            Promote("(v false)"),
            Promote("(q false)"),
            AssertPromoted("f"),
            AssertPromoted("g"),
            AssertPromoted("v"),
            AssertPromoted("q"),
            Expect("(f true)", Error("nope")),
            Expect("(g true)", Error("nope")),
            Expect("(v true)", Error("nope")),
            Expect("(q true)", Error("thing")),
            Expect(
                "(try (f true) (catch :default e :caught))",
                Value(":caught"),
            ),
        ],
    });
}
