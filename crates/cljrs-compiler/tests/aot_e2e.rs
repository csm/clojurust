//! End-to-end AOT compilation tests.
//!
//! Each test writes a `.cljrs` source file, compiles it to a binary via
//! `compile_file`, runs the binary, and asserts on stdout.
//!
//! A core subset (~20 tests) always runs.  The full suite (~120 tests) is
//! gated behind the `aot_full_test` feature:
//!
//! ```sh
//! cargo test -p cljrs-compiler --features aot_full_test
//! ```

use std::process::Command;
use std::sync::Mutex;

mod common;

/// Serialize all AOT tests — each invokes `cargo build` in a harness project,
/// and concurrent cargo processes fight over the crates.io index lock.
#[allow(dead_code)]
static AOT_LOCK: Mutex<()> = Mutex::new(());

/// Compile a `.cljrs` source string to a binary, run it, and return stdout.
#[allow(dead_code)]
fn compile_and_run(name: &str, source: &str) -> String {
    let _guard = AOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let dir = std::env::temp_dir().join("cljrs_aot_tests");
    std::fs::create_dir_all(&dir).unwrap();

    let src_path = dir.join(format!("{name}.cljrs"));
    let bin_path = dir.join(format!("{name}_bin"));

    std::fs::write(&src_path, source).unwrap();

    // compile_file needs a large stack for Clojure eval
    let result = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn({
            let src = src_path.clone();
            let bin = bin_path.clone();
            move || cljrs_compiler::aot::compile_file(&src, &bin, &common::session(vec![]))
        })
        .unwrap()
        .join()
        .unwrap();

    result.unwrap_or_else(|e| panic!("compilation failed for {name}: {e:?}"));

    run_binary(name, &bin_path)
}

/// Run an already-built AOT binary and return its stdout.
///
/// Split out so the gated and ungated paths assert program BEHAVIOUR the same
/// way. A compile that succeeds is not evidence that the program runs: an entry
/// namespace can be created, pass every gate, and still exit 0 having resolved
/// nothing.
fn run_binary(name: &str, bin_path: &std::path::Path) -> String {
    let output = Command::new(bin_path)
        .output()
        .unwrap_or_else(|e| panic!("failed to run {name} binary: {e}"));

    assert!(
        output.status.success(),
        "{name} binary exited with {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    String::from_utf8(output.stdout).unwrap()
}

/// Assert that compiled output matches expected lines.
#[allow(dead_code)]
fn assert_output(name: &str, source: &str, expected: &str) {
    let actual = compile_and_run(name, source);
    assert_eq!(
        actual.trim(),
        expected.trim(),
        "\n--- {name} output mismatch ---\nexpected:\n{expected}\nactual:\n{actual}"
    );
}

// The no-gc AOT blacklist currently rejects these escaping function definitions.
// The no-gc interpreter and JIT paths are covered by the separate fiber tests.
#[test]
#[cfg(not(feature = "no-gc"))]
fn aot_cpu_loop_yields_and_overflow_names_its_fiber() {
    assert_output(
        "fiber_fairness",
        r#"
      (ns fiber-fairness)
      (def finished (atom false))
      (defn spin [n] (loop [i n] (if (zero? i) 42 (recur (dec i)))))
      (defn overflow [n] (+ n (overflow (inc n))))
      (defn -main [& _]
        (let [cpu (future (let [v (spin 5000000)] (reset! finished true) v))
              sibling (future (not @finished))]
          (println @cpu @sibling))
        (println (try @(future (overflow 0))
                      (catch Exception e (clojure.string/includes? (str e) "stack overflow in fiber")))))
    "#,
        "42 true\ntrue",
    );
}

// ── Constants & arithmetic ─────────────────────────────────────────────────

/// The CLI's default extension set always pulls `cljrs-base64` into an AOT
/// harness. A user crate that retained the formerly documented `cljrs_init`
/// spelling must coexist with it: before Base64's hook became crate-specific,
/// this either failed to link or silently called Base64's hook twice.
#[test]
#[allow(clippy::result_large_err)]
fn test_user_rust_init_coexists_with_default_base64_extension() {
    let _guard = AOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let project = tempfile::tempdir().expect("temporary user extension project");
    let crate_dir = project.path().join("legacy-user-extension");
    std::fs::create_dir_all(crate_dir.join("src")).unwrap();

    let interop_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../cljrs-interop")
        .canonicalize()
        .expect("cljrs-interop checkout");
    std::fs::write(
        crate_dir.join("Cargo.toml"),
        format!(
            r#"[package]
name = "legacy_user_extension"
version = "0.1.0"
edition = "2024"

[lib]
crate-type = ["cdylib", "rlib"]

[dependencies]
cljrs-interop = {{ path = {:?} }}
"#,
            interop_dir
        ),
    )
    .unwrap();
    std::fs::write(
        crate_dir.join("src/lib.rs"),
        r#"use cljrs_interop::Registry;

// Keep the old, generic spelling to prove existing user crates remain valid.
#[unsafe(no_mangle)]
pub extern "C" fn cljrs_init(_registry: *mut Registry) {
    println!("legacy-user-init");
}
"#,
    )
    .unwrap();

    let src_path = project.path().join("main.cljrs");
    let bin_path = project.path().join("aot-user-init-bin");
    std::fs::write(&src_path, "(println \"aot-main\")\n").unwrap();

    let rust_config = cljrs_project::config::RustConfig {
        crate_dir,
        init_fn: Some("legacy_user_extension::cljrs_init".into()),
    };
    let session = common::session(vec![]).rust_config(Some(rust_config));
    let result = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn({
            let src = src_path.clone();
            let bin = bin_path.clone();
            move || cljrs_compiler::aot::compile_file(&src, &bin, &session)
        })
        .unwrap()
        .join()
        .unwrap();
    result.unwrap_or_else(|e| panic!("AOT compilation with user init failed: {e:?}"));

    assert_eq!(
        run_binary("user_rust_init", &bin_path).trim(),
        "legacy-user-init\naot-main"
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_constants() {
    assert_output(
        "constants",
        r#"
(println 42)
(println 3.14)
(println true)
(println false)
(println nil)
(println "hello")
(println :foo)
(println \a)
"#,
        "42\n3.14\ntrue\nfalse\nnil\nhello\n:foo\na",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_arithmetic() {
    assert_output(
        "arithmetic",
        r#"
(println (+ 2 3))
(println (- 10 4))
(println (* 6 7))
(println (/ 15 3))
(println (/ 3 2))
(println (try (/ 1 0) (catch Exception e (ex-message e))))
"#,
        "5\n6\n42\n5\n3/2\ndivide by zero",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_unchecked_arithmetic_wraps() {
    assert_output(
        "unchecked_arith",
        r#"
(println (unchecked-add 9223372036854775807 1))
(println (unchecked-multiply 9223372036854775807 2))
"#,
        "-9223372036854775808\n-2",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_primitive_array_dot_product() {
    // ^longs/^long hints drive unboxed array loads + unboxed arithmetic.
    assert_output(
        "prim_array_dot",
        r#"
(defn dot [^longs a ^longs b ^long n]
  (loop [^long i 0 ^long s 0]
    (if (< i n)
      (recur (unchecked-inc i)
             (unchecked-add s (unchecked-multiply (aget a i) (aget b i))))
      s)))
(def a (long-array 4))
(def b (long-array 4))
(dotimes [i 4] (aset a i (inc i)) (aset b i (inc i)))
(println (dot a b 4))
(println (alength a))
"#,
        "30\n4",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_comparison() {
    assert_output(
        "comparison",
        r#"
(println (= 1 1))
(println (= 1 2))
(println (< 1 2))
(println (> 3 2))
(println (<= 5 5))
(println (>= 4 5))
"#,
        "true\nfalse\ntrue\ntrue\ntrue\nfalse",
    );
}

// ── Control flow ───────────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_if_expression() {
    assert_output(
        "if_expr",
        r#"
(println (if true "yes" "no"))
(println (if false "yes" "no"))
(println (if nil "yes" "no"))
(println (if 0 "truthy" "falsy"))
"#,
        "yes\nno\nno\ntruthy",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_when_macro() {
    assert_output(
        "when_macro",
        r#"
(defn check [x]
  (when (> x 0)
    (println "positive")))
(check 5)
(check -1)
(println "done")
"#,
        "positive\ndone",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_cond_macro() {
    assert_output(
        "cond_macro",
        r#"
(defn classify [x]
  (cond
    (< x 0) "negative"
    (= x 0) "zero"
    :else "positive"))
(println (classify -5))
(println (classify 0))
(println (classify 10))
"#,
        "negative\nzero\npositive",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_and_or() {
    assert_output(
        "and_or",
        r#"
(println (and true true))
(println (and true false))
(println (and nil 42))
(println (or false 42))
(println (or nil false "default"))
(println (or false nil))
"#,
        "true\nfalse\nnil\n42\ndefault\nnil",
    );
}

// ── Let & do ───────────────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_let_binding() {
    assert_output(
        "let_binding",
        r#"
(let [x 10
      y (+ x 5)
      z (* y 2)]
  (println z))
"#,
        "30",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_nested_let() {
    assert_output(
        "nested_let",
        r#"
(let [x 1]
  (let [x 2
        y (+ x 10)]
    (println y))
  (println x))
"#,
        "12\n1",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_do_block() {
    assert_output(
        "do_block",
        r#"
(do
  (println "a")
  (println "b")
  (println "c"))
"#,
        "a\nb\nc",
    );
}

// ── Loop & recur ───────────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_loop_recur() {
    assert_output(
        "loop_recur",
        r#"
(println
  (loop [i 0 acc 0]
    (if (= i 10)
      acc
      (recur (+ i 1) (+ acc i)))))
"#,
        "45",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_loop_recur_factorial() {
    assert_output(
        "loop_factorial",
        r#"
(defn factorial [n]
  (loop [i n acc 1]
    (if (<= i 1)
      acc
      (recur (- i 1) (* acc i)))))
(println (factorial 10))
"#,
        "3628800",
    );
}

// ── Functions & closures ───────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_defn_call() {
    assert_output(
        "defn_call",
        r#"
(defn greet [name]
  (str "Hello, " name "!"))
(println (greet "world"))
"#,
        "Hello, world!",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_closure_capture() {
    assert_output(
        "closure_capture",
        r#"
(defn make-adder [n]
  (fn [x] (+ x n)))
(let [add5 (make-adder 5)]
  (println (add5 10))
  (println (add5 20)))
"#,
        "15\n25",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_higher_order_function() {
    assert_output(
        "higher_order",
        r#"
(defn apply-twice [f x]
  (f (f x)))
(println (apply-twice (fn [x] (+ x 1)) 0))
(println (apply-twice (fn [x] (* x 2)) 3))
"#,
        "2\n12",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_anon_fn_reader_macro() {
    // `#(...)` must be expanded to `(fn* ...)` before lowering (the AOT lowerer
    // has no eval-time fallback for the AnonFn reader macro).
    assert_output(
        "anon_fn",
        r#"
(defn sq-sum [xs]
  (reduce + (map #(* % %) xs)))
(println (sq-sum [1 2 3]))
(println (map #(str "-" %) [1 2]))
"#,
        "14\n(-1 -2)",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_reader_conditional() {
    // `#?(...)` / `#?@(...)` must be resolved to the `:rust` branch before
    // lowering (the AOT lowerer has no eval-time fallback for ReaderCond).
    assert_output(
        "reader_cond",
        r#"
(defn pick [] #?(:clj :jvm :rust :native :default :other))
(println (pick))
(println (vec (list 1 #?@(:rust [2 3]) 4)))
"#,
        ":native\n[1 2 3 4]",
    );
}

/// Ungated: AOT lowers through `lower::anf`, so a rule the tree-walker applies
/// and lowering does not is *unconditionally* wrong in a compiled binary —
/// there is no cold tier to mask it. Before the fix every line below answered
/// `nil`.
#[test]
fn test_reader_metadata_survives_compilation() {
    assert_output(
        "reader_metadata",
        r#"
(defn probe []
  [(meta ^{:a 1} [1])
   (meta ^:dyn {:k 1})
   (meta ^String #{1})
   (meta ^:a ^:b [1])
   (meta ^{:a 1} (list 1))
   (meta ^{:a 1} 42)])
(println (pr-str (probe)))
"#,
        "[{:a 1} {:dyn true} {:tag String} {:b true, :a true} nil nil]",
    );
}

#[test]
fn test_recursive_defn() {
    assert_output(
        "recursive_defn",
        r#"
(defn fib [n]
  (if (<= n 1)
    n
    (+ (fib (- n 1)) (fib (- n 2)))))
(println (fib 0))
(println (fib 1))
(println (fib 10))
"#,
        "0\n1\n55",
    );
}

// ── Collections ────────────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_vector_ops() {
    assert_output(
        "vector_ops",
        r#"
(let [v [1 2 3]]
  (println (count v))
  (println (nth v 0))
  (println (nth v 2))
  (println (try (nth v 3) (catch Exception e (ex-message e))))
  (println (conj v 4)))
"#,
        "3\n1\n3\nindex out of bounds: 3 >= 3\n[1 2 3 4]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_vector_get_index() {
    // Exercises the `rt_get` vector-indexing path: an in-range index returns
    // the element; out-of-range (including negative) returns nil, matching
    // Clojure's `get` semantics.
    assert_output(
        "vector_get_index",
        r#"
(let [v [10 20 30]]
  (println (get v 0))
  (println (get v 2))
  (println (get v 3))
  (println (get v -1)))
"#,
        "10\n30\nnil\nnil",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_map_ops() {
    assert_output(
        "map_ops",
        r#"
(let [m {:a 1 :b 2}]
  (println (get m :a))
  (println (get m :c))
  (println (count m)))
"#,
        "1\nnil\n2",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_collection_literals() {
    assert_output(
        "collection_literals",
        r#"
(println (vector 1 2 3))
(println (list 1 2 3))
(println (count (hash-set 1 2 3 2 1)))
"#,
        "[1 2 3]\n(1 2 3)\n3",
    );
}

// ── Destructuring ──────────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_vector_destructuring() {
    assert_output(
        "vec_destructure",
        r#"
(let [[a b c] [10 20 30]]
  (println a)
  (println b)
  (println c))
"#,
        "10\n20\n30",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_map_destructuring() {
    assert_output(
        "map_destructure",
        r#"
(let [{:keys [x y]} {:x 1 :y 2}]
  (println (+ x y)))
"#,
        "3",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_fn_param_destructuring() {
    assert_output(
        "fn_destructure",
        r#"
(defn sum-pair [[a b]]
  (+ a b))
(println (sum-pair [3 7]))
"#,
        "10",
    );
}

// ── Threading macros ───────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_thread_first() {
    assert_output(
        "thread_first",
        r#"
(println (-> 1 (+ 2) (* 3)))
"#,
        "9",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_thread_last() {
    assert_output(
        "thread_last",
        r#"
(println (->> [1 2 3 4 5]
              (filter (fn [x] (> x 2)))
              (map (fn [x] (* x 10)))
              (reduce +)))
"#,
        "120",
    );
}

// ── Try/catch ──────────────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_try_catch() {
    assert_output(
        "try_catch",
        r#"
(println
  (try
    (throw "boom")
    (catch Exception e
      (str "caught: " e))))
"#,
        "caught: boom",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_try_no_exception() {
    assert_output(
        "try_no_exception",
        r#"
(println
  (try
    42
    (catch Exception e
      "error")))
"#,
        "42",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_ex_info_throw_catch() {
    assert_output(
        "ex_info_throw_catch",
        r#"
(println
  (try
    (throw (ex-info "something went wrong" {:code 42}))
    (catch Exception e
      (str (ex-message e) " / " (:code (ex-data e))))))
"#,
        "something went wrong / 42",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_ex_info_data_only() {
    assert_output(
        "ex_info_data_only",
        r#"
(let [e (ex-info "oops" {:x 1 :y 2})]
  (println (ex-message e))
  (println (:x (ex-data e)))
  (println (:y (ex-data e))))
"#,
        "oops\n1\n2",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_try_catch_finally() {
    assert_output(
        "try_catch_finally",
        r#"
(println
  (try
    (throw (ex-info "fail" {}))
    (catch Exception e
      (ex-message e))
    (finally
      (println "cleanup"))))
"#,
        "cleanup\nfail",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_try_no_exception_finally() {
    assert_output(
        "try_no_exception_finally",
        r#"
(println
  (try
    "ok"
    (finally
      (println "done"))))
"#,
        "done\nok",
    );
}

// ── Dynamic vars & binding ─────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_binding() {
    assert_output(
        "binding",
        r#"
(def ^:dynamic *x* 10)
(defn show [] (println *x*))
(show)
(binding [*x* 42]
  (show))
(show)
"#,
        "10\n42\n10",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_set_bang() {
    assert_output(
        "set_bang",
        r#"
(def ^:dynamic *counter* 0)
(binding [*counter* 0]
  (set! *counter* 5)
  (println *counter*))
(println *counter*)
"#,
        "5\n0",
    );
}

// ── Letfn ──────────────────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_letfn_self_recursion() {
    assert_output(
        "letfn_self",
        r#"
(defn test-fact []
  (letfn [(fact [n]
            (if (= n 0) 1 (* n (fact (- n 1)))))]
    (println (fact 5))))
(test-fact)
"#,
        "120",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_letfn_mutual_recursion() {
    assert_output(
        "letfn_mutual",
        r#"
(letfn [(my-even? [n]
          (if (= n 0) true (my-odd? (- n 1))))
        (my-odd? [n]
          (if (= n 0) false (my-even? (- n 1))))]
  (println (my-even? 10))
  (println (my-odd? 7)))
"#,
        "true\ntrue",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_letfn_with_captures() {
    assert_output(
        "letfn_capture",
        r#"
(defn make-counter [start]
  (letfn [(step [n] (+ n start))]
    (println (step 0))
    (println (step 10))))
(make-counter 5)
"#,
        "5\n15",
    );
}

// ── Quote ──────────────────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_quote() {
    assert_output(
        "quote",
        r#"
(println (quote hello))
(println '(1 2 3))
(println ':kw)
"#,
        "hello\n(1 2 3)\n:kw",
    );
}

// ── String operations ──────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_str_concat() {
    assert_output(
        "str_concat",
        r#"
(println (str "a" "b" "c"))
(println (str 1 "-" 2 "-" 3))
(println (str "[" (str nil) "]"))
"#,
        "abc\n1-2-3\n[]",
    );
}

// ── Multi-arity functions ──────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_multi_arity_fn() {
    assert_output(
        "multi_arity",
        r#"
(defn greet
  ([name] (greet "Hello" name))
  ([greeting name] (str greeting ", " name "!")))
(println (greet "world"))
(println (greet "Hi" "there"))
"#,
        "Hello, world!\nHi, there!",
    );
}

// ── Nested macros ──────────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_nested_macros() {
    assert_output(
        "nested_macros",
        r#"
(defn process [x]
  (when (> x 0)
    (cond
      (> x 100) (println "big")
      (> x 10) (println "medium")
      :else (println "small"))))
(process 200)
(process 50)
(process 3)
(process -1)
"#,
        "big\nmedium\nsmall",
    );
}

// ── If-let macro ───────────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_if_let() {
    assert_output(
        "if_let",
        r#"
(defn find-positive [x]
  (if-let [v (when (> x 0) x)]
    (str "found: " v)
    "not found"))
(println (find-positive 5))
(println (find-positive -3))
"#,
        "found: 5\nnot found",
    );
}

// ── Def with initial value ─────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_def_and_use() {
    assert_output(
        "def_use",
        r#"
(def pi 3.14159)
(def tau (* 2 pi))
(println tau)
"#,
        "6.28318",
    );
}

// ── Sequences ──────────────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_first_rest() {
    assert_output(
        "first_rest",
        r#"
(let [xs [10 20 30]]
  (println (first xs))
  (println (rest xs))
  (println (first (rest xs))))
"#,
        "10\n(20 30)\n20",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_next_returns_nil_when_exhausted() {
    // `next` must return nil (not an empty seq) once a collection is exhausted.
    // Regression: the AOT backend lowered both `rest` and `next` to `rt_rest`,
    // so `(next [1])` produced `()` instead of `nil`. Because `()` is truthy,
    // `(when (next coll) ...)` and `doseq`/`loop`-`recur` over `next` never
    // terminated, walking off the end into an unbounded run of nils.
    assert_output(
        "next_nil_exhausted",
        r#"
(println (next [1]))
(println (nil? (next [1])))
(println (when (next [1]) :bug))
(doseq [a [1 2 3]] (println a))
(loop [s (seq [10 20])]
  (when s
    (println (first s))
    (recur (next s))))
(println "done")
"#,
        "nil\ntrue\nnil\n1\n2\n3\n10\n20\ndone",
    );
}

#[test]
fn test_next_on_lazy_sequences() {
    // Issue #500: an exhausted lazy tail printed as nil but remained truthy,
    // adding a spurious nil element to loops that terminate on `next`.
    assert_output(
        "next_lazy_sequences",
        r#"
(defn walk [xs]
  (loop [remaining (seq xs) result []]
    (if remaining
      (recur (next remaining) (conj result (first remaining)))
      result)))
(println (nil? (next (take 1 [:a]))))
(println (nil? (next (take 2 [:a]))))
(println (nil? (seq (rest (take 2 [:a])))))
(println (nil? (seq (next (take 2 [:a])))))
(println (nil? (next (take 2 (list :a)))))
(println (nil? (next (take 2 (range 1)))))
(println (nil? (next (take-while any? [:a]))))
(println (nil? (next (map identity [:a]))))
(println (if (next (take 2 [:a])) :extra :done))
(println (walk (take 3 [:a :b])))
(println (walk (take 0 [:a])))
(println (nil? (seq (lazy-seq nil))))
(println (nil? (seq (lazy-seq (list)))))
(println (nil? (seq (lazy-seq (lazy-seq nil)))))
(println (nil? (next (cons :a (lazy-seq nil)))))
(println (walk (lazy-seq (lazy-seq [:a :b]))))
(def forced (atom 0))
(def xs (lazy-seq (do (swap! forced inc)
                     (cons :a (lazy-seq (do (swap! forced inc) (list :b)))))))
(println @forced)
(println (first (seq xs)) @forced)
(println (first (seq xs)) @forced)
(println (first (next xs)) @forced)
(println (nil? (next (next xs))) @forced)
"#,
        "true\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\n:done\n[:a :b]\n[]\ntrue\ntrue\ntrue\ntrue\n[:a :b]\n0\n:a 1\n:a 1\n:b 2\ntrue 2",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_first_rest_on_string() {
    // `first`/`rest`/`next` must work on seqable values that aren't already
    // seqs — strings, maps, sets.  Regression: `rt_first`/`rt_rest` only handled
    // Vector/List/Cons and fell through to nil / empty-seq for everything else,
    // so `(first "abc")` was nil and `(rest "abc")` was `()`.  tools.cli's
    // clumped-short-option scanner walks `(rest car)` over the option string, so
    // this silently produced bogus tokens (and downstream crashes) in AOT.
    assert_output(
        "first_rest_string",
        r#"
(println (first "abc"))
(println (rest "abc"))
(println (next "a"))
(println (apply str (map (fn [c] (str \- c)) "xy")))
(println (first {:a 1}))
(println (first #{:only}))
"#,
        "a\n(b c)\nnil\n-x-y\n[:a 1]\n:only",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_loop_destructure_extracted_element_escapes() {
    // A vector destructured in a loop body whose extracted element is carried
    // across the back edge via `recur`.  Regression: vector lookups
    // (`first`/`nth`, hence destructuring) return an *interior pointer* into the
    // vector's storage, and escape analysis treated those lookups as
    // non-aliasing.  The temporary `[nil cdr]` vector was region-promoted and
    // freed at the end of each iteration, leaving the recur-carried element
    // dangling — heap corruption / wrong results.  This mirrors tools.cli's
    // `tokenize-args` long-option branch.
    assert_output(
        "loop_destructure_escape",
        r#"
(defn run [args]
  (loop [acc [] [car & cdr] args]
    (if car
      (let [[_ rst] [nil cdr]]
        (recur (conj acc car) rst))
      acc)))
(println (run ["a" "b" "c"]))
"#,
        "[a b c]",
    );
}

// ── Protocols & multimethods ──────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_protocol_basic() {
    assert_output(
        "protocol_basic",
        r#"
(defprotocol Greet
  (greet [this]))
(extend-type Long Greet
  (greet [this] (str "Hello, number " this)))
(extend-type String Greet
  (greet [this] (str "Hello, " this "!")))
(println (greet 42))
(println (greet "world"))
"#,
        "Hello, number 42\nHello, world!",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_protocol_multi_method() {
    assert_output(
        "protocol_multi",
        r#"
(defprotocol Shape
  (area [this])
  (describe [this]))
(extend-type Map Shape
  (area [this] (* (:width this) (:height this)))
  (describe [this] (str (:name this) " area=" (area this))))
(let [rect {:name "rect" :width 3 :height 4}]
  (println (describe rect)))
"#,
        "rect area=12",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_defmulti_basic() {
    assert_output(
        "defmulti_basic",
        r#"
(defmulti animal-sound :type)
(defmethod animal-sound "dog" [a] (str (:name a) " says woof"))
(defmethod animal-sound "cat" [a] (str (:name a) " says meow"))
(defmethod animal-sound :default [a] (str (:name a) " says ???"))
(println (animal-sound {:type "dog" :name "Rex"}))
(println (animal-sound {:type "cat" :name "Whiskers"}))
(println (animal-sound {:type "fish" :name "Nemo"}))
"#,
        "Rex says woof\nWhiskers says meow\nNemo says ???",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_hierarchy_multimethod_cache_and_value_keys() {
    assert_output(
        "hierarchy_multimethod_cache",
        r#"
(defmulti classify identity)
(defmethod classify ::parent [_] :inherited)
(defmethod classify :default [_] :fallback)
(println (classify ::child))
(derive ::child ::middle)
(derive ::middle ::parent)
(println (classify ::child))
(defmulti hierarchy-match identity)
(defmethod hierarchy-match ::parent [_] true)
(defmethod hierarchy-match :default [_] false)
(println [(isa? ::child ::parent) (hierarchy-match ::child)
          (isa? ::unrelated ::parent) (hierarchy-match ::unrelated)
          (isa? [::child] [::parent ::parent]) (hierarchy-match [::child])])
(println (contains? (methods classify) ::parent))
"#,
        ":fallback\n:inherited\n[true true false false false false]\ntrue",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_protocol_in_defn() {
    assert_output(
        "protocol_in_defn",
        r#"
(defprotocol Describable
  (describe [this]))
(extend-type Long Describable
  (describe [this] (str "num:" this)))
(extend-type String Describable
  (describe [this] (str "str:" this)))
(defn describe-all [items]
  (loop [xs items]
    (when (seq xs)
      (println (describe (first xs)))
      (recur (rest xs)))))
(describe-all [1 "hello" 42 "world"])
"#,
        "num:1\nstr:hello\nnum:42\nstr:world",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_defrecord() {
    assert_output(
        "defrecord",
        r#"
(defrecord Point [x y])
(let [p (->Point 3 4)]
  (println (:x p))
  (println (:y p)))
"#,
        "3\n4",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_defrecord_with_protocol() {
    assert_output(
        "defrecord_proto",
        r#"
(defprotocol HasArea
  (area [this]))
(defrecord Circle [radius]
  HasArea
  (area [this] (* 3 (* (:radius this) (:radius this)))))
(defrecord Rect [w h]
  HasArea
  (area [this] (* (:w this) (:h this))))
(println (area (->Circle 5)))
(println (area (->Rect 3 4)))
"#,
        "75\n12",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_deftype() {
    // `deftype` is a macro over the `deftype*` primitive, so the name that has
    // to appear in `expanded_needs_interpreter` is the *expanded* one. Miss it
    // and the form compiles natively into a nil-returning stub: exit 0, wrong
    // answer, no diagnostic. `defrecord` is caught before expansion and so does
    // not cover this path.
    assert_output(
        "deftype",
        r#"
(defprotocol P (pval [x]))
(deftype Box [n] P (pval [_] n))
(println (pval (->Box 9)))
"#,
        "9",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_reify() {
    assert_output(
        "reify",
        r#"
(defprotocol P (pval [x]))
(def r (reify P (pval [_] 7)))
(println (pval r))
"#,
        "7",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_protocol_with_defn_impl() {
    // Protocol function called from a compiled defn, with the impl also
    // calling other compiled functions
    assert_output(
        "protocol_defn_impl",
        r#"
(defprotocol Measurable
  (measure [this]))
(defn double [x] (* x 2))
(extend-type Vector Measurable
  (measure [this] (double (count this))))
(extend-type Map Measurable
  (measure [this] (+ (count this) 100)))
(defn report [thing]
  (str "measure=" (measure thing)))
(println (report [1 2 3]))
(println (report {:a 1 :b 2}))
"#,
        "measure=6\nmeasure=102",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_multimethod_keyword_dispatch() {
    assert_output(
        "multimethod_keyword",
        r#"
(defmulti process :action)
(defmethod process :add [m] (+ (:x m) (:y m)))
(defmethod process :mul [m] (* (:x m) (:y m)))
(defmethod process :default [m] 0)
(println (process {:action :add :x 3 :y 4}))
(println (process {:action :mul :x 5 :y 6}))
(println (process {:action :sub :x 1 :y 2}))
"#,
        "7\n30\n0",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_multimethod_type_dispatch() {
    // type returns symbols, so dispatch values must be symbols too
    assert_output(
        "multimethod_type",
        r#"
(defmulti format-val type)
(defmethod format-val 'Long [v] (str "int:" v))
(defmethod format-val 'String [v] (str "str:" v))
(defmethod format-val 'Vector [v] (str "vec:" (count v)))
(defmethod format-val :default [v] "other")
(println (format-val 42))
(println (format-val "hi"))
(println (format-val [1 2 3]))
(println (format-val nil))
"#,
        "int:42\nstr:hi\nvec:3\nother",
    );
}

// ── Variadic functions ────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_variadic_basic() {
    assert_output(
        "variadic_basic",
        r#"
(defn sum [& nums]
  (loop [xs nums acc 0]
    (if (seq xs)
      (recur (rest xs) (+ acc (first xs)))
      acc)))
(println (sum 1 2 3 4 5))
(println (sum))
(println (sum 10))
"#,
        "15\n0\n10",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_variadic_with_fixed() {
    assert_output(
        "variadic_fixed",
        r#"
(defn log [level & msgs]
  (println (str "[" level "] " (first msgs))))
(log "INFO" "starting up")
(log "ERR" "something broke")
"#,
        "[INFO] starting up\n[ERR] something broke",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_variadic_multi_arity() {
    assert_output(
        "variadic_multi",
        r#"
(defn f
  ([x] (str "one:" x))
  ([x y] (str "two:" x "," y))
  ([x y & more] (str "many:" x "," y "+" (count more))))
(println (f 1))
(println (f 1 2))
(println (f 1 2 3 4 5))
"#,
        "one:1\ntwo:1,2\nmany:1,2+3",
    );
}

// ── Multi-file compilation ─────────────────────────────────────────────────

/// Compile a multi-file program. `deps` is a list of (filename, source) pairs
/// for dependency files. The main file requires them via `ns`/`require`.
#[allow(dead_code)]
fn compile_and_run_multi(name: &str, main_source: &str, deps: &[(&str, &str)]) -> String {
    let _guard = AOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let dir = std::env::temp_dir().join("cljrs_aot_tests");
    std::fs::create_dir_all(&dir).unwrap();

    // Write dependency files into a "src" subdirectory.
    let src_dir = dir.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    for (filename, source) in deps {
        // Create subdirectories if needed (e.g., "mylib/utils.cljrs").
        let dep_path = src_dir.join(filename);
        if let Some(parent) = dep_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&dep_path, source).unwrap();
    }

    let src_path = dir.join(format!("{name}.cljrs"));
    let bin_path = dir.join(format!("{name}_bin"));
    std::fs::write(&src_path, main_source).unwrap();

    let result = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn({
            let src = src_path.clone();
            let bin = bin_path.clone();
            let src_dir = src_dir.clone();
            move || cljrs_compiler::aot::compile_file(&src, &bin, &common::session(vec![src_dir]))
        })
        .unwrap()
        .join()
        .unwrap();

    result.unwrap_or_else(|e| panic!("compilation failed for {name}: {e:?}"));

    let output = std::process::Command::new(&bin_path)
        .output()
        .unwrap_or_else(|e| panic!("failed to run {name} binary: {e}"));

    assert!(
        output.status.success(),
        "{name} binary exited with {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    String::from_utf8(output.stdout).unwrap()
}

#[cfg(feature = "aot_full_test")]
fn assert_output_multi(name: &str, main_source: &str, deps: &[(&str, &str)], expected: &str) {
    let actual = compile_and_run_multi(name, main_source, deps);
    assert_eq!(
        actual.trim(),
        expected.trim(),
        "\n--- {name} output mismatch ---\nexpected:\n{expected}\nactual:\n{actual}"
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_multi_file_basic() {
    assert_output_multi(
        "multi_basic",
        r#"
(ns my-app
  (:require [my-lib :as lib]))
(println (lib/greet "world"))
"#,
        &[(
            "my_lib.cljrs",
            r#"
(ns my-lib)
(defn greet [name]
  (str "Hello, " name "!"))
"#,
        )],
        "Hello, world!",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_multi_file_transitive() {
    assert_output_multi(
        "multi_transitive",
        r#"
(ns my-app
  (:require [services :as svc]))
(println (svc/process "test"))
"#,
        &[
            (
                "utils.cljrs",
                r#"
(ns utils)
(defn wrap [s]
  (str "[" s "]"))
"#,
            ),
            (
                "services.cljrs",
                r#"
(ns services
  (:require [utils :as u]))
(defn process [x]
  (str "result=" (u/wrap x)))
"#,
            ),
        ],
        "result=[test]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_multi_file_refer() {
    assert_output_multi(
        "multi_refer",
        r#"
(ns my-app
  (:require [math-lib :refer [square double-it]]))
(println (square 5))
(println (double-it 7))
"#,
        &[(
            "math_lib.cljrs",
            r#"
(ns math-lib)
(defn square [x] (* x x))
(defn double-it [x] (* 2 x))
"#,
        )],
        "25\n14",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_multi_file_anon_fn() {
    // A required namespace using `#(...)` must compile (the AnonFn reader macro
    // is expanded before lowering). Regression for compiling clojure.tools.cli,
    // whose source uses `#(...)`.
    assert_output_multi(
        "multi_anon_fn",
        r#"
(ns my-app
  (:require [fmt :as fmt]))
(println (fmt/render ["a" "b" "c"]))
"#,
        &[(
            "fmt.cljrs",
            r#"
(ns fmt)
(defn render [items]
  (apply str (map #(str "[" % "]") items)))
"#,
        )],
        "[a][b][c]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_multi_file_reader_conditional() {
    // A required namespace using `#?(...)` must compile (the reader conditional
    // is resolved to the :rust branch before lowering).
    assert_output_multi(
        "multi_reader_cond",
        r#"
(ns my-app
  (:require [plat :as plat]))
(println (plat/label))
"#,
        &[(
            "plat.cljrs",
            r#"
(ns plat)
(defn label []
  (str "on-" #?(:rust "rust" :clj "jvm" :default "other")))
"#,
        )],
        "on-rust",
    );
}

// ── Complex integration test ───────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_fizzbuzz() {
    assert_output(
        "fizzbuzz",
        r#"
(defn fizzbuzz [n]
  (loop [i 1]
    (when (<= i n)
      (cond
        (= 0 (rem i 15)) (println "FizzBuzz")
        (= 0 (rem i 3)) (println "Fizz")
        (= 0 (rem i 5)) (println "Buzz")
        :else (println i))
      (recur (+ i 1)))))
(fizzbuzz 15)
"#,
        "1\n2\nFizz\n4\nBuzz\nFizz\n7\n8\nFizz\nBuzz\n11\nFizz\n13\n14\nFizzBuzz",
    );
}

// ── Apply tests ─────────────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_apply_basic() {
    assert_output("apply_basic", r#"(println (apply + [1 2 3]))"#, "6");
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_apply_multi_arg() {
    assert_output("apply_multi_arg", r#"(println (apply + 1 2 [3 4]))"#, "10");
}

// ── HOF tests ───────────────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_map_basic() {
    assert_output(
        "map_basic",
        r#"
(defn double [x] (* x 2))
(println (map double [1 2 3]))
"#,
        "(2 4 6)",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_filter_basic() {
    assert_output(
        "filter_basic",
        r#"
(defn even? [x] (= 0 (rem x 2)))
(println (filter even? [1 2 3 4 5 6]))
"#,
        "(2 4 6)",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_reduce_2arg() {
    assert_output("reduce_2arg", r#"(println (reduce + [1 2 3 4 5]))"#, "15");
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_reduce_3arg() {
    assert_output(
        "reduce_3arg",
        r#"(println (reduce + 10 [1 2 3 4 5]))"#,
        "25",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_mapv_basic() {
    assert_output(
        "mapv_basic",
        r#"
(defn inc [x] (+ x 1))
(println (mapv inc [10 20 30]))
"#,
        "[11 21 31]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_filterv_basic() {
    assert_output(
        "filterv_basic",
        r#"
(defn pos? [x] (> x 0))
(println (filterv pos? [-1 2 -3 4]))
"#,
        "[2 4]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_some_basic() {
    assert_output(
        "some_basic",
        r#"
(defn even? [x] (if (= 0 (rem x 2)) x nil))
(println (some even? [1 3 4 5]))
"#,
        "4",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_every_basic() {
    assert_output(
        "every_basic",
        r#"
(defn pos? [x] (> x 0))
(println (every? pos? [1 2 3]))
(println (every? pos? [1 -2 3]))
"#,
        "true\nfalse",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_into_basic() {
    assert_output(
        "into_basic",
        r#"(println (into [] (list 1 2 3)))"#,
        "[1 2 3]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_high_arity_closure_call() {
    // Regression: a closure passed to a HOF (reduce) inside a loop over a
    // let-bound collection over-captures enclosing locals, so its compiled
    // arity (captures + params) exceeded the call trampoline's old 8-arg
    // ceiling, which silently returned nil.  All of these must compute the
    // real result, not nil.
    assert_output(
        "high_arity_closure_call",
        r#"
(let [v [10 20 30]]
  (println (loop [i 0 r 0]
             (if (= i 2) r (recur (inc i) (reduce (fn [a x] x) 0 v))))))
(let [v (vec (range 100))]
  (println (loop [i 0 r 0]
             (if (= i 3) r (recur (inc i) (reduce (fn [a x] (+ a x)) 0 v))))))
"#,
        "30\n4950",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_into_set() {
    // Exercises the hash-set target fast path in `rt_into`.
    assert_output(
        "into_set",
        r#"
(println (sort (into #{} [1 2 3 2 1])))
(println (sort (into #{1 2} [2 3 4])))
(println (sort (into #{} (list 5 6 5))))
(println (into #{} nil))
"#,
        "(1 2 3)\n(1 2 3 4)\n(5 6)\n#{}",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_into_map() {
    // Exercises the map target fast path in `rt_into`: eager pair sources and
    // a source map, with last-wins on conflicting keys.
    assert_output(
        "into_map",
        r#"
(println (into {} [[:a 1] [:b 2]]))
(println (into {:a 1 :b 2} [[:b 9] [:c 3]]))
(println (into {} (list [:p 1] [:q 2])))
(println (into {} {:x 1 :y 2}))
(println (into {} nil))
(println (get (into {} (mapv (fn [i] [i (* i i)]) (range 4))) 3))
"#,
        "{:a 1, :b 2}\n{:a 1, :b 9, :c 3}\n{:p 1, :q 2}\n{:x 1, :y 2}\n{}\n9",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_for_comprehension_fusion() {
    // `for` expands to `map`, so these exercise the `(into to (map f coll))`
    // IntoMap fusion — including a lazy `range` source and a map target.
    assert_output(
        "for_comprehension_fusion",
        r#"
(println (into {} (for [i (range 5)] [i (* i i)])))
(println (into [] (for [x [1 2 3]] (* x 10))))
(println (sort (into #{} (for [x [1 1 2 3 3]] x))))
(println (into {} (map (fn [i] [i (+ i 1)]) [10 20])))
(let [c (atom 0)]
  (into [] (for [x (range 6)] (swap! c inc)))
  (println @c))
"#,
        "{0 0, 1 1, 2 4, 3 9, 4 16}\n[10 20 30]\n(1 2 3)\n{10 11, 20 21}\n6",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_repeatedly_count() {
    // Exercises the finite-count fast path in `rt_repeatedly`: the result is
    // realized eagerly into a vector and `f` runs exactly n times.
    assert_output(
        "repeatedly_count",
        r#"
(println (into [] (repeatedly 3 (fn [] :x))))
(println (count (repeatedly 0 (fn [] 1))))
(println (sort (into #{} (repeatedly 5 (fn [] 7)))))
(let [a (atom 0)]
  (dorun (repeatedly 4 (fn [] (swap! a inc))))
  (println @a))
"#,
        "[:x :x :x]\n0\n(7)\n4",
    );
}

// ── Inline expansion tests ──────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_inc_dec() {
    assert_output(
        "inc_dec",
        r#"(println (inc 41)) (println (dec 43))"#,
        "42\n42",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_not() {
    assert_output(
        "not_fn",
        r#"(println (not true)) (println (not false)) (println (not nil))"#,
        "false\ntrue\ntrue",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_not_eq() {
    assert_output(
        "not_eq",
        r#"(println (not= 1 2)) (println (not= 1 1))"#,
        "true\nfalse",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_predicates() {
    assert_output(
        "predicates",
        r#"
(println (zero? 0))
(println (zero? 1))
(println (pos? 5))
(println (neg? -3))
(println (even? 4))
(println (odd? 3))
(println (empty? []))
(println (empty? [1]))
"#,
        "true\nfalse\ntrue\ntrue\ntrue\ntrue\ntrue\nfalse",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_max_min() {
    assert_output(
        "max_min",
        r#"(println (max 3 7)) (println (min 3 7))"#,
        "7\n3",
    );
}

// ── Sequence operation tests ────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_range() {
    assert_output(
        "range_ops",
        r#"
(println (into [] (range 5)))
(println (into [] (range 2 5)))
(println (into [] (range 0 10 3)))
"#,
        "[0 1 2 3 4]\n[2 3 4]\n[0 3 6 9]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_take_drop() {
    assert_output(
        "take_drop",
        r#"
(println (into [] (take 3 [1 2 3 4 5])))
(println (into [] (drop 2 [1 2 3 4 5])))
"#,
        "[1 2 3]\n[3 4 5]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_reverse() {
    assert_output(
        "reverse_op",
        r#"(println (into [] (reverse [1 2 3 4 5])))"#,
        "[5 4 3 2 1]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_sort() {
    assert_output(
        "sort_op",
        r#"(println (into [] (sort [3 1 4 1 5 9 2 6])))"#,
        "[1 1 2 3 4 5 6 9]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_keys_vals() {
    assert_output(
        "keys_vals",
        r#"
(println (sort (keys {:a 1 :b 2 :c 3})))
(println (sort (vals {:a 1 :b 2 :c 3})))
"#,
        "(:a :b :c)\n(1 2 3)",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_concat() {
    assert_output(
        "concat_op",
        r#"(println (into [] (concat [1 2] [3 4] [5])))"#,
        "[1 2 3 4 5]",
    );
}

// ── Type predicate tests ────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_type_predicates() {
    assert_output(
        "type_preds",
        r#"
(println (number? 42))
(println (number? "hi"))
(println (string? "hi"))
(println (keyword? :foo))
(println (symbol? 'bar))
(println (int? 42))
(println (int? 3.14))
"#,
        "true\nfalse\ntrue\ntrue\ntrue\ntrue\nfalse",
    );
}

// ── Atom constructor test ───────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_atom_constructor() {
    assert_output(
        "atom_ctor",
        r#"
(def a (atom 0))
(swap! a inc)
(swap! a inc)
(println @a)
"#,
        "2",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_atom_reset() {
    assert_output(
        "atom_reset",
        r#"
(def a (atom 0))
(println @a)
(reset! a 42)
(println @a)
(reset! a "hello")
(println @a)
"#,
        "0\n42\nhello",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_atom_swap_with_args() {
    assert_output(
        "atom_swap_args",
        r#"
(def a (atom 10))
(swap! a + 5)
(println @a)
(swap! a * 2)
(println @a)
(swap! a - 3)
(println @a)
"#,
        "15\n30\n27",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_atom_swap_extra_args() {
    assert_output(
        "atom_swap_extra",
        r#"
(def a (atom []))
(swap! a conj 1)
(swap! a conj 2)
(swap! a conj 3)
(println @a)
"#,
        "[1 2 3]",
    );
}

// ── Keyword-as-function tests ───────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_keyword_as_function() {
    assert_output(
        "kw_as_fn",
        r#"
(def m {:name "Alice" :age 30})
(println (:name m))
(println (:age m))
(println (:missing m))
"#,
        "Alice\n30\nnil",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_keyword_as_function_nested() {
    assert_output(
        "kw_as_fn_nested",
        r#"
(def data [{:name "Alice"} {:name "Bob"} {:name "Carol"}])
(println (map :name data))
"#,
        "(Alice Bob Carol)",
    );
}

// ── Lazy sequence tests ─────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_lazy_seq_basic() {
    assert_output(
        "lazy_seq_basic",
        r#"
(defn my-range [n]
  (letfn [(go [i]
            (lazy-seq
              (when (< i n)
                (cons i (go (+ i 1))))))]
    (go 0)))
(println (into [] (my-range 5)))
"#,
        "[0 1 2 3 4]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_lazy_seq_infinite() {
    assert_output(
        "lazy_seq_infinite",
        r#"
(defn naturals []
  (letfn [(go [n]
            (lazy-seq (cons n (go (+ n 1)))))]
    (go 0)))
(println (into [] (take 5 (naturals))))
"#,
        "[0 1 2 3 4]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_lazy_seq_fibonacci() {
    assert_output(
        "lazy_seq_fib",
        r#"
(defn fibs []
  (letfn [(go [a b]
            (lazy-seq (cons a (go b (+ a b)))))]
    (go 0 1)))
(println (into [] (take 10 (fibs))))
"#,
        "[0 1 1 2 3 5 8 13 21 34]",
    );
}

// ── More HOF tests ──────────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_group_by() {
    assert_output(
        "group_by",
        r#"
(defn even? [x] (= 0 (rem x 2)))
(def result (group-by even? [1 2 3 4 5 6]))
(println (get result true))
(println (get result false))
"#,
        "[2 4 6]\n[1 3 5]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_frequencies() {
    assert_output(
        "frequencies",
        r#"(println (sort (frequencies [:a :b :a :c :b :a])))"#,
        "([:a 3] [:b 2] [:c 1])",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_keep() {
    assert_output(
        "keep_fn",
        r#"
(defn pos-or-nil [x] (if (> x 0) x nil))
(println (into [] (keep pos-or-nil [-2 -1 0 1 2 3])))
"#,
        "[1 2 3]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_remove() {
    assert_output(
        "remove_fn",
        r#"
(defn even? [x] (= 0 (rem x 2)))
(println (into [] (remove even? [1 2 3 4 5 6])))
"#,
        "[1 3 5]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_map_indexed() {
    assert_output(
        "map_indexed_fn",
        r#"
(defn pair [i x] (vector i x))
(println (into [] (map-indexed pair [:a :b :c])))
"#,
        "[[0 :a] [1 :b] [2 :c]]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_partition() {
    assert_output(
        "partition_fn",
        r#"(println (into [] (partition 2 [1 2 3 4 5 6])))"#,
        "[(1 2) (3 4) (5 6)]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_partition_3arg() {
    assert_output(
        "partition_3arg_fn",
        r#"(println (into [] (partition 2 1 [1 2 3 4])))"#,
        "[(1 2) (2 3) (3 4)]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_partition_4arg() {
    assert_output(
        "partition_4arg_fn",
        r#"(println (into [] (partition 2 2 (repeat nil) [1 2 3])))"#,
        "[(1 2) (3 nil)]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_zipmap() {
    assert_output(
        "zipmap_fn",
        r#"(println (sort (zipmap [:a :b :c] [1 2 3])))"#,
        "([:a 1] [:b 2] [:c 3])",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_comp() {
    assert_output(
        "comp_fn",
        r#"
(defn double [x] (* x 2))
(def double-inc (comp inc double))
(println (double-inc 5))
"#,
        "11",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_partial() {
    assert_output(
        "partial_fn",
        r#"
(def add5 (partial + 5))
(println (add5 10))
(println (add5 20))
"#,
        "15\n25",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_complement() {
    assert_output(
        "complement_fn",
        r#"
(defn even? [x] (= 0 (rem x 2)))
(def odd? (complement even?))
(println (into [] (filter odd? [1 2 3 4 5 6])))
"#,
        "[1 3 5]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_juxt() {
    assert_output(
        "juxt_fn",
        r#"
(def stats (juxt count first last))
(println (stats [10 20 30 40]))
"#,
        "[4 10 40]",
    );
}

// ── Multi-arity str/println ──────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_str_multi_arity() {
    assert_output(
        "str_multi_arity",
        r#"
(println (str "hello" " " "world"))
(println (str 1 "-" 2 "-" 3))
(println (str))
(println (str "only"))
"#,
        "hello world\n1-2-3\n\nonly",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_println_multi_arity() {
    assert_output(
        "println_multi_arity",
        r#"
(println "a" "b" "c")
(println 1 2 3)
(println)
"#,
        "a b c\n1 2 3\n",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_str_in_expression() {
    assert_output(
        "str_in_expr",
        r#"
(defn greet [first last]
  (str "Hello, " first " " last "!"))
(println (greet "John" "Doe"))
"#,
        "Hello, John Doe!",
    );
}

// ── with-out-str ────────────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_with_out_str_basic() {
    assert_output(
        "with_out_str_basic",
        r#"
(let [s (with-out-str (println "hello") (println "world"))]
  (println (str "captured: " s)))
"#,
        "captured: hello\nworld\n",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_with_out_str_nested() {
    assert_output(
        "with_out_str_nested",
        r#"
(let [s (with-out-str
          (print "a")
          (let [inner (with-out-str (print "b"))]
            (print inner))
          (print "c"))]
  (println s))
"#,
        "abc",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_with_out_str_empty() {
    assert_output(
        "with_out_str_empty",
        r#"
(let [s (with-out-str)]
  (println (str "got:" s ":")))
"#,
        "got::",
    );
}

// ── Recur in defn (non-loop) ─────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_recur_in_defn() {
    assert_output(
        "recur_in_defn",
        r#"
(defn countdown [n]
  (if (> n 0)
    (recur (- n 1))
    n))
(println (countdown 10))
"#,
        "0",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_recur_in_defn_accumulator() {
    assert_output(
        "recur_defn_acc",
        r#"
(defn sum-to [n acc]
  (if (= n 0)
    acc
    (recur (- n 1) (+ acc n))))
(println (sum-to 100 0))
"#,
        "5050",
    );
}

// ── Let destructuring ───────────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_let_vector_destructuring() {
    assert_output(
        "let_vec_destr",
        r#"
(let [[a b c] [1 2 3]]
  (println a b c))
"#,
        "1 2 3",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_let_map_destructuring() {
    assert_output(
        "let_map_destr",
        r#"
(let [{:keys [x y]} {:x 10 :y 20}]
  (println (+ x y)))
"#,
        "30",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_let_nested_destructuring() {
    assert_output(
        "let_nested_destr",
        r#"
(let [[a [b c]] [1 [2 3]]]
  (println a b c))
"#,
        "1 2 3",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_let_rest_destructuring() {
    assert_output(
        "let_rest_destr",
        r#"
(let [[head & tail] [1 2 3 4 5]]
  (println head)
  (println (into [] tail)))
"#,
        "1\n[2 3 4 5]",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_let_map_as_destructuring() {
    assert_output(
        "let_map_as_destr",
        r#"
(let [{:keys [a b] :as m} {:a 1 :b 2 :c 3}]
  (println a b)
  (println (count m)))
"#,
        "1 2\n3",
    );
}

// ── Direct inter-function calls ─────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_direct_call_basic() {
    assert_output(
        "direct_call_basic",
        r#"
(defn double [x] (* x 2))
(defn quadruple [x] (double (double x)))
(println (quadruple 5))
"#,
        "20",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_direct_call_mutual() {
    assert_output(
        "direct_call_mutual",
        r#"
(defn add1 [x] (+ x 1))
(defn add2 [x] (add1 (add1 x)))
(defn add4 [x] (add2 (add2 x)))
(println (add4 10))
"#,
        "14",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_direct_call_multi_arity() {
    assert_output(
        "direct_call_multi_arity",
        r#"
(defn greet
  ([name] (greet "Hello" name))
  ([greeting name] (str greeting ", " name "!")))
(println (greet "World"))
(println (greet "Hi" "Alice"))
"#,
        "Hello, World!\nHi, Alice!",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_direct_call_with_variadic_fallback() {
    // Variadic calls should still go through rt_call (not direct call).
    assert_output(
        "direct_call_variadic_fallback",
        r#"
(defn fixed [x y] (+ x y))
(defn vararg [& xs] (reduce + 0 xs))
(println (fixed 3 4))
(println (vararg 1 2 3))
"#,
        "7\n6",
    );
}

// ── clojure.test integration ─────────────────────────────────────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_clojure_test_basic() {
    assert_output(
        "clojure_test_basic",
        r#"
(ns test-basic
  (:require [clojure.test :refer [deftest is testing run-tests]]))

(deftest test-math
  (testing "addition"
    (is (= 4 (+ 2 2)))
    (is (= 0 (+ 0 0))))
  (testing "subtraction"
    (is (= 2 (- 4 2)))))

(deftest test-strings
  (is (= "hello world" (str "hello" " " "world"))))

(run-tests)
"#,
        "\nTesting test-basic\n\nRan 2 tests containing 4 assertions.\n0 failures, 0 errors.",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_clojure_test_with_failure() {
    // We only check that the binary runs and reports the failure correctly.
    let output = compile_and_run(
        "clojure_test_failure",
        r#"
(ns test-fail
  (:require [clojure.test :refer [deftest is run-tests]]))

(deftest test-wrong
  (is (= 5 (+ 2 2))))

(run-tests)
"#,
    );
    assert!(
        output.contains("1 failures"),
        "expected failure report, got: {output}"
    );
    assert!(
        output.contains("FAIL in"),
        "expected FAIL message, got: {output}"
    );
}

// ── Versioned namespaces (compile-time snapshot) ────────────────────────────

/// Build a two-commit git fixture and return `(dir, src_dir, sha_v1)`.
/// `src/mylib.cljrs` — v1: `the-answer` = 1; v2 (HEAD): `the-answer` = 2.
/// Both versions have `bump`, a counter over an atom in the namespace.
fn make_versioned_lib_repo() -> (tempfile::TempDir, std::path::PathBuf, String) {
    use std::path::Path;

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("git command failed to start");
        assert!(
            out.status.success(),
            "git {args:?} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let src_dir = root.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();

    git_ok(&root, &["init", "-q", "-b", "main"]);
    // Override any global commit.gpgsign so test commits don't invoke a
    // signing server.
    git_ok(&root, &["config", "commit.gpgsign", "false"]);

    let lib_file = src_dir.join("mylib.cljrs");
    std::fs::write(
        &lib_file,
        "(def the-answer 1)\n(defn describe [] (str \"v\" the-answer))\n\
         (def state (atom 0))\n(defn bump [] (swap! state inc))\n",
    )
    .unwrap();
    git_ok(&root, &["add", "."]);
    git_ok(&root, &["commit", "-q", "-m", "v1"]);
    let sha_out = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let sha_v1 = String::from_utf8(sha_out.stdout)
        .unwrap()
        .trim()
        .to_string();

    std::fs::write(
        &lib_file,
        "(def the-answer 2)\n(defn describe [] (str \"v\" the-answer))\n\
         (def state (atom 0))\n(defn bump [] (swap! state inc))\n",
    )
    .unwrap();
    git_ok(&root, &["add", "."]);
    git_ok(&root, &["commit", "-q", "-m", "v2"]);

    (dir, src_dir, sha_v1)
}

/// An AOT binary that pins a library namespace runs without the git repo,
/// without source files, and without a cljrs cache (`HOME` redirected): the
/// pinned source is fetched at compile time and embedded in the binary.
#[test]
#[cfg(feature = "aot_full_test")]
fn test_versioned_snapshot_is_self_contained() {
    let _guard = AOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let (repo_dir, src_dir, sha_v1) = make_versioned_lib_repo();

    let out_dir = tempfile::tempdir().unwrap();
    let src_path = out_dir.path().join("versioned_app.cljrs");
    let bin_path = out_dir.path().join("versioned_app_bin");

    // Both pin styles: a versioned require and a bare versioned symbol; plus
    // the HEAD require to prove the live binding coexists untouched.
    let app_source = format!(
        r#"
(require '[mylib@{sha} :as v1])
(require '[mylib])
(println (v1/describe))
(println mylib/the-answer@{sha})
(println mylib/the-answer)
"#,
        sha = sha_v1
    );
    std::fs::write(&src_path, app_source).unwrap();

    let result = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn({
            let src = src_path.clone();
            let bin = bin_path.clone();
            let src_dir = src_dir.clone();
            move || cljrs_compiler::aot::compile_file(&src, &bin, &common::session(vec![src_dir]))
        })
        .unwrap()
        .join()
        .unwrap();
    result.unwrap_or_else(|e| panic!("versioned AOT compilation failed: {e:?}"));

    // Delete the library repo (source files AND git history) and run the
    // binary from an empty cwd with HOME pointing at an empty dir (defeats
    // ~/.cljrs caches).  The pinned values must come from embedded sources.
    drop(repo_dir);
    let empty_home = tempfile::tempdir().unwrap();
    let empty_cwd = tempfile::tempdir().unwrap();

    let output = Command::new(&bin_path)
        .current_dir(empty_cwd.path())
        .env("HOME", empty_home.path())
        .output()
        .expect("failed to run versioned binary");
    assert!(
        output.status.success(),
        "versioned binary exited with {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout.trim(),
        "v1\n1\n2",
        "pinned values must be v1 and HEAD must stay v2; got:\n{stdout}"
    );
}

// ── Regression: issue #199 — format ignores width/flag specifiers ─────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_format_width_flags() {
    assert_output(
        "format_width_flags",
        r#"
(println (format "%-5s" "ab"))
(println (format "%-5s|" "ab"))
(println (format "%-15s%s" "a" "b"))
(println (format "%s %s" "a" "b"))
(println (format "%d" 5))
(println (format "%5d" 42))
(println (format "%-5d" 42))
(println (format "%05d" 42))
(println (format "%+d" 42))
(println (format "%5s" "ab"))
"#,
        "ab   \nab   |\na              b\na b\n5\n   42\n42   \n00042\n+42\n   ab",
    );
}

// ── Regression: issue #198 — into rejects lazy-seq / cons as target ──────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_into_lazy_seq_target() {
    assert_output(
        "into_lazy_seq_target",
        r#"
(println (vec (into (map inc [1 2]) [9])))
(println (vec (into (seq [1 2]) [9])))
(println (count (into (map inc [1 2]) [])))
"#,
        "[9 2 3]\n[9 1 2]\n2",
    );
}

/// A pin pointing at a commit that does not exist fails the *compile*, not
/// the deployed binary.
#[test]
#[cfg(feature = "aot_full_test")]
fn test_versioned_bad_commit_fails_at_compile_time() {
    let _guard = AOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let (_repo_dir, src_dir, _sha_v1) = make_versioned_lib_repo();

    let out_dir = tempfile::tempdir().unwrap();
    let src_path = out_dir.path().join("bad_pin_app.cljrs");
    let bin_path = out_dir.path().join("bad_pin_app_bin");

    // Valid hash format, nonexistent commit.
    std::fs::write(
        &src_path,
        "(println mylib/the-answer@aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa)\n",
    )
    .unwrap();

    let result = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn({
            let src = src_path.clone();
            let bin = bin_path.clone();
            let src_dir = src_dir.clone();
            move || cljrs_compiler::aot::compile_file(&src, &bin, &common::session(vec![src_dir]))
        })
        .unwrap()
        .join()
        .unwrap();

    let err = result.expect_err("compile must fail for a nonexistent pinned commit");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("aaaaaaa"),
        "error should mention the bad commit: {msg}"
    );
}

// ── Regression: clojure.string/join with char elements (issue #200) ─────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_string_join_char_elements_aot() {
    assert_output(
        "string_join_chars",
        r#"
(require '[clojure.string :as s])
(defn -main [& _]
  (println (s/join [\8 \0]))
  (println (s/join "-" [\8 \0])))
"#,
        "80\n8-0",
    );
}

// ── Issue #209: ::keyword resolution through macros (AOT path) ────────────────

#[test]
#[cfg(feature = "aot_full_test")]
fn test_auto_kw_through_if_not_aot() {
    // ::kw must resolve to the call-site namespace in AOT-compiled code, not
    // the macro definition namespace.
    assert_output(
        "auto_kw_if_not",
        r#"
(ns my.app)
(defn check [v]
  (if-not (= v ::error) :WRONG :right))
(defn -main [& _]
  (println (check ::error))
  (println (check ::other)))
"#,
        ":right\n:WRONG",
    );
}

#[test]
#[cfg(feature = "aot_full_test")]
fn test_auto_kw_qualified_keyword_aot() {
    // Verify the keyword is fully namespace-qualified in the output.
    assert_output(
        "auto_kw_qualified",
        r#"
(ns acme.core)
(defn -main [& _]
  (println ::status))
"#,
        ":acme.core/status",
    );
}

/// Compile `source` with the opacity gate on, returning the compile result.
fn compile_gated(name: &str, source: &str) -> cljrs_compiler::aot::AotResult<()> {
    let _guard = AOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let dir = std::env::temp_dir().join("cljrs_aot_tests");
    std::fs::create_dir_all(&dir).unwrap();
    let src_path = dir.join(format!("{name}.cljrs"));
    let bin_path = dir.join(format!("{name}_bin"));
    std::fs::write(&src_path, source).unwrap();

    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn({
            let src = src_path.clone();
            let bin = bin_path.clone();
            move || {
                cljrs_compiler::aot::compile_file(
                    &src,
                    &bin,
                    &common::session(vec![])
                        .opacity(cljrs_compiler::aot::OpacityPolicy::RequireFullyCompiled),
                )
            }
        })
        .unwrap()
        .join()
        .unwrap()
}

/// Compile under `RequireFullyCompiled` and run the result.
///
/// The gate rejects any embedded source text, so a program that reaches a
/// binary here MUST have taken the structural entry-ns path. Running it then
/// proves the namespace that path establishes actually resolves.
#[cfg(feature = "aot_full_test")]
fn compile_gated_and_run(name: &str, source: &str) -> String {
    let _guard = AOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let dir = std::env::temp_dir().join("cljrs_aot_tests");
    std::fs::create_dir_all(&dir).unwrap();
    let src_path = dir.join(format!("{name}.cljrs"));
    let bin_path = dir.join(format!("{name}_bin"));
    std::fs::write(&src_path, source).unwrap();

    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn({
            let src = src_path.clone();
            let bin = bin_path.clone();
            move || {
                cljrs_compiler::aot::compile_file(
                    &src,
                    &bin,
                    &common::session(vec![])
                        .opacity(cljrs_compiler::aot::OpacityPolicy::RequireFullyCompiled),
                )
            }
        })
        .unwrap()
        .join()
        .unwrap()
        .unwrap_or_else(|e| panic!("gated compilation failed for {name}: {e:?}"));

    run_binary(name, &bin_path)
}

#[test]
#[cfg(feature = "aot_full_test")]
fn structural_entry_ns_compiles_opaquely_and_runs() {
    // The `ns` form is the only interpreted form, so the entry namespace is
    // established structurally and no text is embedded — which is what lets the
    // gate pass at all. The harness then resolves `-main` through `*ns*`, so
    // this also pins the `sync_star_ns` binding: without it the program exits 0
    // having run nothing, and a compile-only test would still be green.
    let out = compile_gated_and_run(
        "gate_structural_ns",
        r#"
(ns my-app)
(defn weigh [x] (+ (* x 31) 7))
(defn -main [& _] (println (weigh 10)))
"#,
    );
    assert_eq!(out.trim(), "317");
}

#[test]
#[cfg(feature = "aot_full_test")]
fn structural_entry_ns_keeps_referred_names_resolvable() {
    // The regression this PR's review caught: `:refer` was dropped from the
    // structurally emitted spec, so `square` lowered to LoadGlobal(my-app,
    // "square") and resolved to nil at runtime. `rt_call` on a nil callee
    // returns nil rather than erroring, so the binary printed "nil" and exited
    // 0. Only running it and reading stdout catches that.
    let out = compile_gated_and_run(
        "gate_structural_ns_refer",
        r#"
(ns my-app
  (:require [clojure.string :refer [upper-case]]))
(defn -main [& _] (println (upper-case "ok")))
"#,
    );
    assert_eq!(out.trim(), "OK");
}

#[test]
fn require_fully_compiled_rejects_embedded_source() {
    let err = compile_gated(
        "gate_rejects",
        r#"
(defprotocol IWeigh (weigh [this x]))
(defrecord Weigher [bias] IWeigh (weigh [this x] (+ (* x 31) (:bias this))))
(defn -main [& _] (println (weigh (->Weigher 7) 10)))
"#,
    )
    .expect_err("gate must reject a program whose forms ship as source");

    let cljrs_compiler::aot::AotError::SourceEmbedded(audit) = &err else {
        panic!("expected SourceEmbedded, got {err:?}");
    };
    assert!(!audit.is_clean());
    assert!(audit.total_bytes() > 0);

    let rendered = err.to_string();
    assert!(rendered.contains("--require-fully-compiled"), "{rendered}");
    assert!(rendered.contains("defn"), "{rendered}");
}

#[test]
fn require_fully_compiled_accepts_plain_defn() {
    compile_gated(
        "gate_accepts",
        r#"
(defn weigh [x] (+ (* x 31) 7))
(defn total [n] (reduce + (map weigh (range n))))
"#,
    )
    .expect("a defn-only program must pass the gate");
}

#[cfg(feature = "wasm-aot")]
#[test]
fn require_fully_compiled_rejects_an_incomplete_wasm_module() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("omit.cljrs");
    std::fs::write(
        &src,
        "(defmulti route (fn [m] (:kind m)))\n\
         (defmethod route :alpha [m] (:v m))\n\
         (defn add [a b] (+ a b))\n",
    )
    .expect("write");
    let out = dir.path().join("omit.wasm");
    let err = cljrs_compiler::aot::compile_file_to_wasm(
        &src,
        &out,
        &common::session(vec![]).opacity(cljrs_compiler::aot::OpacityPolicy::RequireFullyCompiled),
    )
    .expect_err("defmulti/defmethod cannot be lowered, so the module is incomplete");
    let msg = format!("{err}");
    assert!(msg.contains("defmulti"), "names the dropped form: {msg}");
    assert!(!out.exists(), "nothing may be written on rejection");
}

#[cfg(feature = "wasm-aot")]
#[test]
fn require_fully_compiled_accepts_a_complete_wasm_module() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("clean.cljrs");
    std::fs::write(&src, "(defn add [a b] (+ a b))\n").expect("write");
    let out = dir.path().join("clean.wasm");
    cljrs_compiler::aot::compile_file_to_wasm(
        &src,
        &out,
        &common::session(vec![]).opacity(cljrs_compiler::aot::OpacityPolicy::RequireFullyCompiled),
    )
    .expect("a plain defn lowers, so nothing is omitted");
    assert!(out.exists());
}

/// Lazy thunk errors must cross the native ABI as catchable exceptions.
#[test]
fn test_lazy_realization_errors() {
    assert_output(
        "lazy_realization_errors",
        r#"
(defn broken [] (lazy-seq (throw (ex-info "bad-sequence" {}))))
(println
  [(try (count (broken)) (catch Exception _ :count))
   (try (first (broken)) (catch Exception _ :first))
   (try (rest (broken)) (catch Exception _ :rest))
   (try (seq (broken)) (catch Exception _ :seq))
   (try (next (cons :a (broken))) (catch Exception _ :next))
   (try (apply vector (broken)) (catch Exception _ :apply))
   (try (into [] (map identity (broken))) (catch Exception _ :into))
   (try (= (broken) '(1)) (catch Exception _ :equal))
   (try (hash (broken)) (catch Exception _ :hash))
   (try (pr-str (broken)) (catch Exception _ :print))])
"#,
        "[:count :first :rest :seq :next :apply :into :equal :hash :print]",
    );
}

#[test]
fn aot_root_fiber_supports_blocking_surface() {
    let stdout = compile_and_run(
        "root_fiber_surface",
        r#"
      (ns fiber-main (:require [clojure.core.async :as a]))
      (def ^:dynamic *x* :root)
      (println @(future 42))
      (println @(future @(future (sleep 1) 42)))
      (println (deref (future (deref (future (sleep 1) 42)))))
      (println (a/<!! (a/io-thread (sleep 1) :io)))
      (println (try @(future (throw (ex-info "failure" {:x :caught})))
                    (catch Exception e (:x (ex-data e)))))
      (println (try (try (throw (ex-info "original" {})) (finally nil))
                    (catch Exception e :rethrow)))
      (def counter (atom 0))
      (println (try (swap! counter (fn [_] (throw (ex-info "swap failure" {}))))
                    (catch Exception e :swap-caught)))
      (println (try (apply (fn [x] x) []) (catch Exception e :apply-caught)))
      (defn -main []
        (println (binding [*x* :conveyed] @(future *x*))))
    "#,
    );
    assert_eq!(stdout.lines().filter(|l| *l == "42").count(), 3, "{stdout}");
    assert!(stdout.contains(":io"), "{stdout}");
    assert!(stdout.contains(":conveyed"), "{stdout}");
    assert!(stdout.contains(":caught"), "{stdout}");
    assert!(stdout.contains(":rethrow"), "{stdout}");
    assert!(stdout.contains(":swap-caught"), "{stdout}");
    assert!(stdout.contains(":apply-caught"), "{stdout}");
}

#[test]
fn aot_test_harness_runs_blocking_test_bodies() {
    let _guard = AOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("cljrs_fiber_test_harness_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("fiber_test.cljrs"),
        r#"
      (ns fiber-test (:require [clojure.test :refer [deftest is]]
                               [clojure.core.async :as a]))
      (deftest blocking-test
        (is (= 42 @(future @(future 42))))
        (is (= :ready (a/<!! (a/io-thread (sleep 1) :ready)))))
    "#,
    )
    .unwrap();
    let bin = dir.join("fiber_tests");
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn({
            let dir = dir.clone();
            let bin = bin.clone();
            move || cljrs_compiler::aot::compile_test_harness(&dir, &bin, &[])
        })
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
    let stdout = run_binary("fiber_tests", &bin);
    assert!(stdout.contains("2 passed, 0 failed, 0 errors"), "{stdout}");
}

#[test]
fn test_aot_resource_failure_exits_cleanly_and_dumps_stats() {
    let _guard = AOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let project = tempfile::tempdir().unwrap();
    let crate_dir = project.path().join("gas-extension");
    std::fs::create_dir_all(crate_dir.join("src")).unwrap();
    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    std::fs::write(
        crate_dir.join("Cargo.toml"),
        format!(
            r#"
[package]
name = "gas_extension"
version = "0.1.0"
edition = "2024"
[dependencies]
cljrs-interop = {{ path = {:?} }}
cljrs-runtime = {{ path = {:?} }}
"#,
            workspace.join("cljrs-interop").canonicalize().unwrap(),
            workspace.join("cljrs-runtime").canonicalize().unwrap()
        ),
    )
    .unwrap();
    std::fs::write(
        crate_dir.join("src/lib.rs"),
        r#"
#[unsafe(no_mangle)]
pub extern "C" fn gas_init(_registry: *mut cljrs_interop::Registry) {
    std::mem::forget(cljrs_runtime::env::gas::GasGuard::install(
        cljrs_runtime::env::gas::GasMeter::new(0)));
}
"#,
    )
    .unwrap();
    let source = project.path().join("main.cljrs");
    let binary = project.path().join("resource-failure");
    let stats = project.path().join("gc-stats.txt");
    std::fs::write(&source, "(println :unreachable)\n").unwrap();
    let config = cljrs_project::config::RustConfig {
        crate_dir,
        init_fn: Some("gas_extension::gas_init".into()),
    };
    let session = common::session(vec![]).rust_config(Some(config));
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn({
            let source = source.clone();
            let binary = binary.clone();
            move || cljrs_compiler::aot::compile_file(&source, &binary, &session)
        })
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
    let output = Command::new(binary)
        .env("CLJRS_GC_STATS", &stats)
        .env("RUST_BACKTRACE", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("gas exhausted"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(!stderr.contains("stack backtrace"), "{stderr}");
    assert!(!std::fs::read_to_string(stats).unwrap().is_empty());
}

#[test]
fn aot_uncaught_top_level_throw_stops_before_main() {
    let _guard = AOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("throw.cljrs");
    let binary = dir.path().join("throw-bin");
    let stats = dir.path().join("stats.txt");
    std::fs::write(
        &source,
        r#"
      (defn -main [] (println :main-must-not-run))
      (throw (ex-info "top-level boom" {:reason :review}))
    "#,
    )
    .unwrap();
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn({
            let source = source.clone();
            let binary = binary.clone();
            move || cljrs_compiler::aot::compile_file(&source, &binary, &common::session(vec![]))
        })
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
    let output = Command::new(binary)
        .env("CLJRS_GC_STATS", &stats)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("top-level boom"), "{stderr}");
    assert!(!stdout.contains(":main-must-not-run"), "{stdout}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(!std::fs::read_to_string(stats).unwrap().is_empty());
}

// ── spawn-isolate ───────────────────────────────────────────────────────────

/// `spawn-isolate` in an AOT binary: every isolate builds its own runtime in
/// the harness and loads its entry point from code compiled into the binary.
///
/// One program covers an entry point in a compiled dependency, an isolate that
/// spawns another, a thrown `ex-info`, channel ends moved to the new isolate,
/// an entry point in the program's own (entry) namespace, and a namespace that
/// is not in the binary. The expected output is what `cljrs run` prints for
/// the same sources.
#[test]
fn aot_spawn_isolate_loads_compiled_namespaces_in_each_isolate() {
    let _guard = AOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let project = tempfile::tempdir().unwrap();
    let src_dir = project.path().join("src");
    std::fs::create_dir_all(src_dir.join("demo")).unwrap();
    std::fs::write(
        src_dir.join("demo/work.cljrs"),
        r#"
(ns demo.work
  (:require [clojure.core.async :refer [spawn-isolate isolate-put! isolate-take!]]))
(defn square [n] (* n n))
(defn nested [n] @(spawn-isolate 'demo.work/square n))
(defn boom [n] (throw (ex-info "boom" {:n n})))
(defn echo [rx tx] (isolate-put! tx (update @(isolate-take! rx) :n inc)) :done)
"#,
    )
    .unwrap();
    let source = src_dir.join("demo/main.cljrs");
    std::fs::write(
        &source,
        r#"
(ns demo.main
  (:require [clojure.core.async :refer [spawn-isolate isolate-chan isolate-put! isolate-take!]]
            [demo.work :as work]))
(println :top-level)
(defn local [m] (assoc m :via :entry-ns (:k m) (count (:xs m))))
(defn -main [& args]
  (println (mapv deref (mapv #(spawn-isolate 'demo.work/square %) [2 3 4])))
  (println @(spawn-isolate 'demo.work/nested 5))
  (println (try @(spawn-isolate 'demo.work/boom 7) (catch Exception e (ex-data e))))
  (let [[to-tx to-rx] (isolate-chan)
        [from-tx from-rx] (isolate-chan)
        done (spawn-isolate 'demo.work/echo to-rx from-tx)]
    (isolate-put! to-tx {:n 1})
    (println @(isolate-take! from-rx) @done))
  (println @(spawn-isolate 'demo.main/local {:k :len :xs [1 2 3]}))
  (println (try @(spawn-isolate 'demo.missing/f) (catch Exception _ :not-loadable))))
"#,
    )
    .unwrap();
    let binary = project.path().join("spawn-isolate");
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn({
            let source = source.clone();
            let binary = binary.clone();
            move || {
                cljrs_compiler::aot::compile_file(&source, &binary, &common::session(vec![src_dir]))
            }
        })
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
    let stdout = run_binary("spawn-isolate", &binary);
    assert_eq!(
        stdout.trim(),
        // The second `:top-level` is the isolate that loads `demo.main`: its
        // top-level forms run again there, and `-main` does not.
        ":top-level\n\
         [4 9 16]\n\
         25\n\
         {:n 7}\n\
         {:n 2} :done\n\
         :top-level\n\
         {:k :len, :xs [1 2 3], :via :entry-ns, :len 3}\n\
         :not-loadable",
        "{stdout}"
    );
}

/// `spawn-isolate` in a compiled test binary (`cljrs test` AOT): the harness
/// installs an isolate factory too, and a test namespace is loadable in the
/// new isolate from the source bundled into the binary.
#[test]
fn aot_test_harness_spawns_isolates() {
    let _guard = AOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let project = tempfile::tempdir().unwrap();
    let dir = project.path().join("tests");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("isolate_test.cljrs"),
        r#"
(ns isolate-test
  (:require [clojure.test :refer [deftest is]]
            [clojure.core.async :refer [spawn-isolate]]))
(defn add [a b] (+ a b))
(deftest spawns
  (is (= 42 @(spawn-isolate 'isolate-test/add 40 2))))
"#,
    )
    .unwrap();
    let bin = project.path().join("isolate_tests");
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn({
            let dir = dir.clone();
            let bin = bin.clone();
            move || cljrs_compiler::aot::compile_test_harness(&dir, &bin, &[])
        })
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
    let stdout = run_binary("isolate_tests", &bin);
    assert!(stdout.contains("1 passed, 0 failed, 0 errors"), "{stdout}");
}

/// A versioned symbol resolves once per isolate, not once per process.
///
/// AOT object code is shared by every isolate, so one call site
/// (`mylib/bump@sha` inside `tick`) runs on the main isolate and on a spawned
/// one. Each must get the function from its own copy of the pinned namespace:
/// the spawned isolate counts from 1 and leaves the main isolate's counter
/// alone. A value cached in the call site itself would hand the main
/// isolate's function, with its atom, to the other thread.
#[test]
fn aot_versioned_symbols_resolve_per_isolate() {
    let _guard = AOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_repo_dir, lib_src_dir, sha) = make_versioned_lib_repo();
    let project = tempfile::tempdir().unwrap();
    let src_dir = project.path().join("src");
    std::fs::create_dir_all(src_dir.join("app")).unwrap();
    let source = src_dir.join("app/main.cljrs");
    std::fs::write(
        &source,
        format!(
            r#"
(ns app.main
  (:require [clojure.core.async :refer [spawn-isolate]]))
(defn tick [] (mylib/bump@{sha}))
(defn -main [& _]
  (println (tick) (tick))
  (println (mapv deref (mapv (fn [_] (spawn-isolate 'app.main/tick)) (range 3))))
  (println (tick)))
"#
        ),
    )
    .unwrap();
    let binary = project.path().join("versioned-isolates");
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn({
            let source = source.clone();
            let binary = binary.clone();
            move || {
                cljrs_compiler::aot::compile_file(
                    &source,
                    &binary,
                    &common::session(vec![src_dir, lib_src_dir]),
                )
            }
        })
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
    let stdout = run_binary("versioned-isolates", &binary);
    assert_eq!(stdout.trim(), "1 2\n[1 1 1]\n3", "{stdout}");
}

// ── Compiled helpers must agree with the interpreter ─────────────────────────

/// The `rt_*` bridges have native fast paths for common types.  Each of these
/// inputs misses the fast path, and used to get nil, false or the input back.
#[test]
#[cfg(not(feature = "no-gc"))]
fn aot_collection_ops_handle_uncommon_inputs() {
    assert_output(
        "uncommon_inputs",
        r#"
(defn do-assoc [c k v] (assoc c k v))
(defn do-conj [c v] (conj c v))
(defn do-get [c k] (get c k))
(defn do-lt [a b] (< a b))
(defn do-seq [c] (seq c))
(defn do-cons [x c] (cons x c))
(defn do-empty [c] (empty? c))
(defn -main [& _]
  (println (do-assoc [1 2 3] 1 :b) (do-assoc nil :a 1))
  (println (do-conj nil 1) (do-conj {} [:a 1]))
  (println (do-get #{:a} :a) (do-get "abc" 1))
  (println (do-lt 1 (/ 3 2)) (do-lt 1 (bigint "100000000000000000000")))
  (println (vector? (do-seq [1 2])) (do-cons 0 [1 2]))
  (println (do-empty "") (do-empty [1])))
"#,
        "[1 :b 3] {:a 1}\n(1) {:a 1}\n:a b\ntrue true\nfalse (0 1 2)\ntrue false",
    );
}

/// A named `defn` takes the Var it recurses through as a hidden first
/// parameter.  Region promotion passed the function value there instead.
#[test]
#[cfg(not(feature = "no-gc"))]
fn aot_recursive_fn_with_discarded_collection_result() {
    assert_output(
        "recursive_region",
        r#"
(defn tree [d] (if (zero? d) [nil nil] [(tree (dec d)) (tree (dec d))]))
(defn -main [& _]
  (dotimes [_ 3] (tree 3))
  (println :ok))
"#,
        ":ok",
    );
}

/// Allocations made under a long-running compiled `-main`, through both loop
/// back-edges and direct calls, must be collectable, and what is still live
/// must survive the collections.
#[test]
#[cfg(not(feature = "no-gc"))]
fn aot_loop_and_call_temporaries_are_reclaimed() {
    let source = r#"
(defn pick [n] (first [[n (str "s" n)] :x]))
(defn tree [d] (if (zero? d) [nil nil] [(tree (dec d)) (tree (dec d))]))
(defn size [t] (let [[l r] t] (if l (+ 1 (size l) (size r)) 1)))
(defn -main [& _]
  (let [keep (tree 6)]
    (loop [i 0, last-pick (pick 0), total 0]
      (if (< i 3000)
        (let [p (pick i)]
          (when-not (= (nth last-pick 1) (str "s" (nth last-pick 0)))
            (println "corrupt" i))
          (recur (inc i) p (+ total (size (tree 4)))))
        (println total (size keep) (nth last-pick 1))))))
"#;
    assert_output("reclaim", source, "93000 127 s2999");

    let dir = std::env::temp_dir().join("cljrs_aot_tests");
    let stats = dir.join("reclaim_gc_stats.txt");
    let output = Command::new(dir.join("reclaim_bin"))
        .env("CLJRS_MEMORY_SOFT_LIMIT_MB", "4")
        .env("CLJRS_GC_STATS", &stats)
        .output()
        .expect("run reclaim binary");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "93000 127 s2999"
    );

    let report = std::fs::read_to_string(&stats).expect("GC stats");
    let count = |label: &str| -> u64 {
        report
            .lines()
            .find_map(|line| line.trim().strip_prefix(label))
            .and_then(|rest| rest.trim().parse().ok())
            .unwrap_or_else(|| panic!("no {label} in:\n{report}"))
    };
    let allocated = report
        .lines()
        .find_map(|line| line.trim().strip_prefix("GC allocations:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .expect("allocation count");
    assert!(
        count("Objects freed by GC:") > allocated / 2,
        "most temporaries should be freed:\n{report}"
    );
}

/// Issue #557: aliases resolve at compile time, in nested and mapped
/// functions and in `#'` var refs.
#[test]
#[cfg(not(feature = "no-gc"))]
fn aot_namespace_aliases_in_nested_fns() {
    assert_output(
        "nested_aliases",
        r##"
(ns nested.aliases (:require [clojure.string :as s]))
(defn f [parts] (map (fn [x] (s/trimr x)) parts))
(defn g [parts] (mapv (fn [x] ((fn [y] (s/trimr y)) x)) parts))
(defn h [] (mapv (fn [_] #'s/trimr) [1]))
(println (doall (f ["abc  "])) (g ["de  "]) ((first (h)) "fg  "))
"##,
        r#"(abc) [de] fg"#,
    );
}

/// Issue #557: compiled functions and closures with many physical arguments
/// (the rest list and captures count) work through every call route.
#[test]
#[cfg(not(feature = "no-gc"))]
fn aot_many_argument_functions() {
    assert_output(
        "many_args",
        r##"
(defn f9 [p0 p1 p2 p3 p4 p5 p6 p7 p8] [p0 p1 p2 p3 p4 p5 p6 p7 p8])
(defn f20 [p0 p1 p2 p3 p4 p5 p6 p7 p8 p9 p10 p11 p12 p13 p14 p15 p16 p17 p18 p19] (+ p0 p1 p2 p3 p4 p5 p6 p7 p8 p9 p10 p11 p12 p13 p14 p15 p16 p17 p18 p19))
(defn r8 [p0 p1 p2 p3 p4 p5 p6 p7 & more] [p7 more])
(defn make [n] (let [c0 (+ n 0) c1 (+ n 1) c2 (+ n 2) c3 (+ n 3) c4 (+ n 4) c5 (+ n 5) c6 (+ n 6) c7 (+ n 7) c8 (+ n 8) c9 (+ n 9) c10 (+ n 10) c11 (+ n 11) c12 (+ n 12) c13 (+ n 13) c14 (+ n 14) c15 (+ n 15) c16 (+ n 16) c17 (+ n 17) c18 (+ n 18) c19 (+ n 19)] (fn [p0 p1 p2 p3 p4 p5 p6 p7 p8 p9 p10 p11 & more] [(+ c0 c1 c2 c3 c4 c5 c6 c7 c8 c9 c10 c11 c12 c13 c14 c15 c16 c17 c18 c19) p11 more])))
(println (f9 1 2 3 4 5 6 7 8 9) (apply f9 [1 2 3 4 5 6 7 8 9]))
(println (f20 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20) (apply f20 [1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20]))
(println (r8 1 2 3 4 5 6 7 8 9 10) (apply r8 [1 2 3 4 5 6 7 8]))
(println ((make 100) 1 2 3 4 5 6 7 8 9 10 11 12 13))
"##,
        r#"[1 2 3 4 5 6 7 8 9] [1 2 3 4 5 6 7 8 9]
210 210
[8 (9 10)] [8 nil]
[2190 12 (13)]"#,
    );
}

/// Issue #557: compiled code realizes only as much of `apply`'s final argument
/// as choosing an arity needs.
#[test]
#[cfg(not(feature = "no-gc"))]
fn aot_lazy_apply() {
    assert_output(
        "lazy_apply",
        include_str!("../../../tests/fixtures/lazy_apply.cljc"),
        "done",
    );
}

/// A function too wide for compiled code is rejected when compiling rather
/// than failing when the binary calls it.
#[test]
#[cfg(not(feature = "no-gc"))]
fn aot_rejects_functions_wider_than_the_native_maximum() {
    let _guard = AOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("too_wide.cljrs");
    let bin = dir.path().join("too_wide_bin");
    let params: String = (0..=cljrs_ir::MAX_NATIVE_ARITY)
        .map(|i| format!("p{i} "))
        .collect();
    std::fs::write(&src, format!("(defn wide [{params}] p0)\n(println :ok)\n")).unwrap();
    let error = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            cljrs_compiler::aot::compile_file(&src, &bin, &common::session(vec![]))
                .err()
                .map(|e| format!("{e:?}"))
        })
        .unwrap()
        .join()
        .unwrap()
        .expect("compilation should fail");
    assert!(error.contains("native arguments"), "{error}");
}

// ── Record constructors (issue #557) ─────────────────────────────────────

#[test]
#[cfg(not(feature = "no-gc"))]
fn test_record_constructor_syntax() {
    let out = compile_and_run_multi(
        "record_ctors",
        r#"
(ns record-ctors
  (:require [ctors.shapes :as s :refer [Box boxed]]))
(defrecord Local [x])
(defn make [v] [(Box. v) (new s/Box v) (ctors.shapes.Box. v) (boxed v) (Local. v) (new Local v)])
(defn shadowed [] (let [Local. (fn [x] x)] (Local. :shadowed)))
(println (loop [i 0 acc nil]
           (if (< i 200) (recur (inc i) (mapv :value (take 4 (make i)))) acc)))
(println (map :x (drop 4 (make 7))))
(println (= (s/->Box 1) (first (make 1))) (shadowed))
(println (ex-message (java.lang.Exception. "boom")) (ex-message (new Exception "bang")))
"#,
        &[(
            "ctors/shapes.cljrs",
            r#"
(ns ctors.shapes)
(defrecord Box [value])
(defmacro boxed [x] `(Box. ~x))
"#,
        )],
    );
    assert_eq!(
        out.trim(),
        "[199 199 199 199]\n(7 7)\ntrue :shadowed\nboom bang"
    );
}

// ── Qualified definition forms ───────────────────────────────────────────────

/// `core/defmacro` and `core/defonce` run at startup like the bare spellings.
/// `core` means `clojure.core` only while the entry namespace is current, and
/// the file ends in another one.
#[test]
#[cfg(not(feature = "no-gc"))]
fn test_qualified_defmacro_and_defonce() {
    assert_output(
        "qualified_defs",
        r#"
(ns qualified-defs.setup (:require [clojure.core :as core]))
(core/defmacro twice [x] `(do ~x ~x))
(core/defonce base 40)
(clojure.core/defonce base 1)
(ns qualified-defs (:require [clojure.string :as core]))
(clojure.core/defn -main [& _]
  (qualified-defs.setup/twice (println (+ qualified-defs.setup/base 2) (core/trim " x "))))
"#,
        "42 x\n42 x",
    );
}

// ── `:use` (issue #557) ──────────────────────────────────────────────────

#[test]
#[cfg(not(feature = "no-gc"))]
fn test_ns_use() {
    let out = compile_and_run_multi(
        "ns_use",
        r#"
(ns ns-use
  (:use clojure.set
        [uselib.core :only [alpha] :rename {alpha a}]
        (uselib [other :exclude [hidden-one]])))
(use '[uselib.top :only (top)])
(println (loop [i 0 acc nil]
           (if (< i 200) (recur (inc i) [(a) (delta) (top) (count (union #{1} #{2}))]) acc)))
"#,
        &[
            (
                "uselib/core.cljrs",
                "(ns uselib.core (:use uselib.deep)) (defn alpha [] (deep))",
            ),
            ("uselib/deep.cljrs", "(ns uselib.deep) (defn deep [] :deep)"),
            (
                "uselib/other.cljrs",
                "(ns uselib.other) (defn delta [] :delta) (defn hidden-one [] 1)",
            ),
            ("uselib/top.cljrs", "(ns uselib.top) (defn top [] :top)"),
        ],
    );
    assert_eq!(out.trim(), "[:deep :delta :top 2]");
}
