//! Differential correctness harness for every native execution tier.
//!
//! The source program is byte-for-byte identical in all four runs. Only the
//! execution policy changes: tree-walk, eager IR, eager JIT, or native AOT.
//! Each case emits a small machine-readable value/error record, which keeps
//! tier-specific diagnostics and process formatting out of the comparison.

use std::collections::BTreeMap;
use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const PROGRAM: &str = r#"
(defn parity-mod [a b] (mod a b))
(defn parity-literals [] [#"[a-z]+" 1/3 1.25M])
(defn parity-fib [n]
  (if (<= n 1)
    n
    (+ (parity-fib (- n 1)) (parity-fib (- n 2)))))
(defn parity-seq-loop [coll]
  (loop [s (seq coll) acc []]
    (if s
      (recur (next s) (conj acc (first s)))
      acc)))
(defn parity-add [a b] (+ a b))
(defn parity-sub [a b] (- a b))
(defn parity-mul [a b] (* a b))
(defn parity-kwargs [& {:keys [a b] :or {b 5}}] [a b])
(defn parity-kwargs-fixed [x & {:keys [a]}] [x a])
;; `:as` observes the normalized rest value itself, so it pins the cases where
;; that value is not a freshly built map: no arguments and a lone `nil` both
;; bind `nil`, and a lone trailing map is handed back as-is (issue #368).
(defn parity-kwargs-as [& {:keys [a] :or {a 0} :as m}] [a m])
(defn parity-seq-rest [& [a b]] [a b])
(def parity-or-default-count (atom 0))
(defn parity-or-default
  ;; An `:or` default is an ordinary argument of `(get m :k default)`, so it is
  ;; evaluated on every call — including calls that supply the key.  The atom
  ;; counts how many times it actually ran (issue #363).
  [{:keys [x] :or {x (do (swap! parity-or-default-count inc) 1)}}]
  x)
;; `loop` binds like `let` on entry: a later initializer sees the loop-local,
;; not a shadowed outer binding; `recur` still evaluates every argument against
;; the current iteration before rebinding them together (issue #477).
(defn parity-loop-init [x]
  (let [a 40]
    (loop [a x b (inc a) swap? true]
      (if swap?
        (recur b a false)
        [a b]))))
(defn parity-loop-init-destructure [x]
  (let [a 40]
    (loop [[a] [x] b (inc a)]
      [a b])))
(defn parity-loop-init-closure [x]
  (let [a 40]
    (loop [a x f (fn [] a)]
      (f))))
(def parity-input [1 2 3 4])
(def parity-literal-sink nil)
(def parity-seq-sink nil)

;; Drive every function well beyond the low JIT threshold used by the harness.
;; The other policies execute these exact calls in their selected tier too.
(dotimes [_ 50]
  (parity-mod 10 3)
  (parity-fib 8)
  (parity-add 1 2)
  (parity-sub 2 1)
  (parity-mul 2 3)
  ;; 50 calls that all supply `:x`; each still evaluates the default.
  (parity-or-default {:x 7})
  ;; The kwargs arities have to go native too, or the JIT tier below silently
  ;; compares eager-IR output for them and `rt_kwargs_map`'s JIT symbol
  ;; registration goes untested.  Both call shapes are exercised: alternating
  ;; key/value arguments and a trailing map.
  (parity-kwargs :a 1)
  (parity-kwargs {:a 2 :b 4})
  (parity-kwargs :a 1 {:b 9})
  (parity-kwargs-fixed 0 :a 3)
  (parity-kwargs-as)
  (parity-kwargs-as nil)
  (parity-kwargs-as {:a 3})
  (try (parity-kwargs :a 1 :b) (catch Exception e nil))
  (parity-seq-rest 1 2)
  (parity-loop-init 2)
  (parity-loop-init-destructure 2)
  (parity-loop-init-closure 2)
  ;; Keeping allocation-heavy results reachable also prevents AOT's region
  ;; optimizer from turning the JIT warm-up into an allocation stress test.
  (def parity-literal-sink (parity-literals))
  (def parity-seq-sink (parity-seq-loop parity-input)))

(println (str "mod|value|" (pr-str (parity-mod -10 3))))
;; Keep a direct literal call alongside the hot function call. This locks down
;; ANF binary-fold normalization and the compiler's boxed Mod path separately.
(println (str "mod-literal|value|" (pr-str (mod -10 3))))
(println (str "literals|value|" (pr-str (parity-literals))))
(println (str "recursive-aot|value|" (pr-str (parity-fib 10))))
(println (str "seq-loop|value|" (pr-str (parity-seq-loop parity-input))))
(println (str "overflow-add|value|"
              (pr-str (parity-add 9223372036854775807 1))))
(println (str "overflow-sub-low|value|"
              (pr-str (parity-sub -9223372036854775808 1))))
(println (str "overflow-sub-high|value|"
              (pr-str (parity-sub 9223372036854775807 -1))))
(println (str "overflow-mul|value|"
              (pr-str (parity-mul 9223372036854775807 2))))
;; Hit and miss, in that order, so the effect count below is 50 + 2 either way.
(println (str "or-default-hit|value|" (pr-str (parity-or-default {:x 7}))))
(println (str "or-default-miss|value|" (pr-str (parity-or-default {}))))
(println (str "or-default-effects|value|" (pr-str @parity-or-default-count)))
(println (str "kwargs|value|" (pr-str (parity-kwargs :a 1))))
(println (str "kwargs-fixed|value|" (pr-str (parity-kwargs-fixed 0 :a 3))))
(println (str "kwargs-map|value|" (pr-str (parity-kwargs {:a 2 :b 4}))))
;; A trailing map merges over the key/value pairs before it, and wins on a
;; clash — Clojure 1.11's calling convention.
(println (str "kwargs-mixed|value|" (pr-str (parity-kwargs :a 1 {:b 9}))))
(println (str "kwargs-none|value|" (pr-str (parity-kwargs-as))))
(println (str "kwargs-nil|value|" (pr-str (parity-kwargs-as nil))))
(println (str "kwargs-as-map|value|" (pr-str (parity-kwargs-as {:a 3}))))
;; A dangling key is a caller error on every tier, not a panic and not a
;; silently dropped argument.
(println
  (str "kwargs-odd|"
       (try
         (str "value|" (pr-str (parity-kwargs :a 1 :b)))
         (catch Exception e
           (str "error|" (ex-message e))))))
(println (str "seq-rest|value|" (pr-str (parity-seq-rest 1 2))))
(println (str "loop-init|value|" (pr-str (parity-loop-init 2))))
(println (str "loop-init-destructure|value|"
              (pr-str (parity-loop-init-destructure 2))))
(println (str "loop-init-closure|value|" (pr-str (parity-loop-init-closure 2))))
(println (str "loop-init-top-level|value|"
              (pr-str (loop [loop-a 2 b loop-a] b))))
(println
  (str "arithmetic-error|"
       (try
         (str "value|" (pr-str (mod 1 0)))
         (catch Exception e
           (str "error|" (ex-message e))))))
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Value(String),
    Error(String),
}

#[derive(Clone, Copy, Debug)]
enum Tier {
    TreeWalk,
    EagerIr,
    Jit,
    #[cfg(not(feature = "no-gc"))]
    Aot,
}

impl Tier {
    fn name(self) -> &'static str {
        match self {
            Self::TreeWalk => "tree-walk",
            Self::EagerIr => "eager-ir",
            Self::Jit => "jit",
            #[cfg(not(feature = "no-gc"))]
            Self::Aot => "aot",
        }
    }
}

/// Read a child pipe to the end on its own thread, so a child that writes more
/// than a pipe buffer holds cannot block while the parent waits for it.
fn drain(pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut pipe = pipe;
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes).expect("read child output");
        bytes
    })
}

fn wait_with_timeout(mut command: Command, tier: Tier, timeout: Duration) -> Output {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .unwrap_or_else(|e| panic!("failed to spawn {}: {e}", tier.name()));
    let stdout = drain(child.stdout.take().expect("piped stdout"));
    let stderr = drain(child.stderr.take().expect("piped stderr"));
    let deadline = Instant::now() + timeout;
    let (status, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (status, false),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                break (child.wait().expect("collect timed-out child"), true);
            }
            Err(e) => panic!("failed to poll {}: {e}", tier.name()),
        }
    };
    let output = Output {
        status,
        stdout: stdout.join().expect("stdout reader"),
        stderr: stderr.join().expect("stderr reader"),
    };
    assert!(
        !timed_out,
        "{} exceeded {:?} (possible non-terminating compiled loop)\nstdout:\n{}\nstderr:\n{}",
        tier.name(),
        timeout,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    output
}

fn cli_command(script: &std::path::Path, tier: Tier) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cljrs"));
    command
        .env_remove("CLJRS_NO_IR")
        .env_remove("CLJRS_NO_JIT")
        .env_remove("CLJRS_EAGER_LOWER")
        .env_remove("CLJRS_IR_THRESHOLD")
        .env_remove("CLJRS_JIT_THRESHOLD")
        .env_remove("CLJRS_OSR_THRESHOLD");

    match tier {
        Tier::TreeWalk => {
            command.args(["--ir-threshold", "0", "--jit-threshold", "0", "run"]);
        }
        Tier::EagerIr => {
            command
                .args(["--ir-threshold", "0", "--jit-threshold", "0", "run"])
                .env("CLJRS_EAGER_LOWER", "1");
        }
        Tier::Jit => {
            command
                .args([
                    "-X",
                    "debug:jit",
                    "--ir-threshold",
                    "0",
                    "--jit-threshold",
                    "5",
                    "run",
                ])
                .env("CLJRS_EAGER_LOWER", "1");
        }
        #[cfg(not(feature = "no-gc"))]
        Tier::Aot => unreachable!("AOT uses its compiled binary"),
    }
    command.arg(script);
    command
}

fn run_cli(script: &std::path::Path, tier: Tier) -> Output {
    let output = wait_with_timeout(cli_command(script, tier), tier, Duration::from_secs(120));
    assert!(
        output.status.success(),
        "{} failed with {:?}\nstdout:\n{}\nstderr:\n{}",
        tier.name(),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    if matches!(tier, Tier::Jit) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("compiled  arity_id="),
            "JIT run never published native code; stderr:\n{stderr}"
        );
    }
    output
}

#[cfg(not(feature = "no-gc"))]
fn run_aot(script: &std::path::Path, binary: &std::path::Path) -> Output {
    let src = script.to_path_buf();
    let bin = binary.to_path_buf();
    thread::Builder::new()
        .name("tier-parity-aot-build".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            cljrs_compiler::aot::compile_file(
                &src,
                &bin,
                &cljrs_compiler::extensions::CompileSession::default(),
            )
        })
        .expect("spawn AOT compiler")
        .join()
        .expect("AOT compiler panicked")
        .expect("AOT compilation failed");

    let command = Command::new(binary);
    let output = wait_with_timeout(command, Tier::Aot, Duration::from_secs(120));
    assert!(
        output.status.success(),
        "AOT binary failed with {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    output
}

fn parse_records(tier: Tier, output: &Output) -> BTreeMap<String, Outcome> {
    let stdout = String::from_utf8(output.stdout.clone()).expect("UTF-8 stdout");
    let mut records = BTreeMap::new();
    for line in stdout.lines() {
        let mut fields = line.splitn(3, '|');
        let (Some(case), Some(kind), Some(payload)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let outcome = match kind {
            "value" => Outcome::Value(payload.to_string()),
            "error" => Outcome::Error(payload.to_string()),
            _ => continue,
        };
        assert!(
            records.insert(case.to_string(), outcome).is_none(),
            "{} emitted duplicate record for {case}",
            tier.name()
        );
    }
    records
}

#[test]
fn same_vector_checks_finish_on_shared_expression_graphs() {
    let temp = tempfile::tempdir().expect("temporary harness directory");
    let script = temp.path().join("shared_vector.cljrs");
    std::fs::write(
        &script,
        r#"
        (defn expression [depth]
          (loop [i depth e [:const 2]]
            (if (zero? i) e (recur (dec i) [:mul e e]))))

        ;; This graph has 35 vector objects and over 17 billion unfolded leaves.
        (let [x (expression 34)
              before {:expression x :cursor [0 0]}
              rebuilds (fn [unchanged?]
                         (reduce + (for [i [1 2 3 4 5]]
                                     (let [after (assoc before :cursor [i i])
                                           old (:expression before)
                                           new (:expression after)]
                                       (assert (identical? old new) "cursor updates share the expression")
                                       (if (unchanged? old new) 0 1)))))]
          (assert (= 0 (rebuilds =) (rebuilds #(or (identical? %1 %2) (= %1 %2))))
                  "neither unchanged-document gate rebuilds")
          (assert (zero? (compare x x)) "the shared expression compares equal"))
        "#,
    )
    .expect("write shared-vector program");

    run_cli(&script, Tier::TreeWalk);
    run_cli(&script, Tier::EagerIr);
}

#[test]
fn values_and_errors_match_across_all_execution_tiers() {
    let temp = tempfile::tempdir().expect("temporary harness directory");
    let script = temp.path().join("tier_parity.cljrs");
    #[cfg(not(feature = "no-gc"))]
    let binary = temp.path().join("tier_parity_aot");
    std::fs::write(&script, PROGRAM).expect("write parity program");

    let tree = parse_records(Tier::TreeWalk, &run_cli(&script, Tier::TreeWalk));
    assert_eq!(tree.len(), 26, "tree-walk records: {tree:?}");
    let eager_ir = parse_records(Tier::EagerIr, &run_cli(&script, Tier::EagerIr));
    let jit = parse_records(Tier::Jit, &run_cli(&script, Tier::Jit));
    // The general escaping-closure fixture is rejected by the no-GC AOT blacklist.
    #[cfg(not(feature = "no-gc"))]
    let aot = parse_records(Tier::Aot, &run_aot(&script, &binary));

    assert_eq!(eager_ir, tree, "eager IR diverged from tree-walk");
    assert_eq!(jit, tree, "JIT diverged from tree-walk");
    #[cfg(not(feature = "no-gc"))]
    assert_eq!(aot, tree, "AOT diverged from tree-walk");

    assert_eq!(tree["mod"], Outcome::Value("2".to_string()));
    assert_eq!(tree["mod-literal"], Outcome::Value("2".to_string()));
    assert_eq!(
        tree["literals"],
        Outcome::Value("[#\"[a-z]+\" 1/3 1.25M]".to_string())
    );
    assert_eq!(tree["recursive-aot"], Outcome::Value("55".to_string()));
    // The key is present, so the default loses — but it still ran, once per
    // call: 50 warm-up calls plus the hit and the miss below.
    assert_eq!(tree["or-default-hit"], Outcome::Value("7".to_string()));
    assert_eq!(tree["or-default-miss"], Outcome::Value("1".to_string()));
    assert_eq!(tree["or-default-effects"], Outcome::Value("52".to_string()));
    assert_eq!(tree["seq-loop"], Outcome::Value("[1 2 3 4]".to_string()));
    assert_eq!(tree["kwargs"], Outcome::Value("[1 5]".to_string()));
    assert_eq!(tree["kwargs-fixed"], Outcome::Value("[0 3]".to_string()));
    assert_eq!(tree["kwargs-map"], Outcome::Value("[2 4]".to_string()));
    assert_eq!(tree["kwargs-mixed"], Outcome::Value("[1 9]".to_string()));
    // No arguments and a lone `nil` both normalize to `nil`, so `:as` binds
    // `nil` rather than an empty map, matching Clojure.
    assert_eq!(tree["kwargs-none"], Outcome::Value("[0 nil]".to_string()));
    assert_eq!(tree["kwargs-nil"], Outcome::Value("[0 nil]".to_string()));
    assert_eq!(
        tree["kwargs-as-map"],
        Outcome::Value("[3 {:a 3}]".to_string())
    );
    assert_eq!(
        tree["kwargs-odd"],
        Outcome::Error("No value supplied for key: :b".to_string())
    );
    assert_eq!(tree["seq-rest"], Outcome::Value("[1 2]".to_string()));
    assert_eq!(tree["loop-init"], Outcome::Value("[3 2]".to_string()));
    assert_eq!(
        tree["loop-init-destructure"],
        Outcome::Value("[2 3]".to_string())
    );
    assert_eq!(tree["loop-init-closure"], Outcome::Value("2".to_string()));
    assert_eq!(tree["loop-init-top-level"], Outcome::Value("2".to_string()));
    assert_eq!(
        tree["overflow-add"],
        Outcome::Value("9223372036854775808N".to_string())
    );
    assert_eq!(
        tree["overflow-sub-low"],
        Outcome::Value("-9223372036854775809N".to_string())
    );
    assert_eq!(
        tree["overflow-sub-high"],
        Outcome::Value("9223372036854775808N".to_string())
    );
    assert_eq!(
        tree["overflow-mul"],
        Outcome::Value("18446744073709551614N".to_string())
    );
    assert_eq!(
        tree["arithmetic-error"],
        Outcome::Error("mod by zero".to_string())
    );
}

// ── Builtins across argument types ───────────────────────────────────────────
//
// Compiled code and the IR interpreter have their own entry points for many
// `clojure.core` builtins, with fast paths for common types.  A fast path that
// answers for a type it does not handle diverges silently, so this calls each
// operation with every kind of value, not only the ones it is meant for, and
// requires every tier to return the same value or throw.
//
// `let` destructuring of maps, sets and strings is deliberately absent: the
// tree walker accepts inputs there that compiled code rejects.

/// Collections and look-alikes, as source expressions.  Each call site builds
/// its own, so a transient or array mutated by one case cannot reach another.
const COLLECTIONS: &[&str] = &[
    "nil",
    "[]",
    "[1 2 3]",
    "(list 1 2)",
    "{}",
    "{:a 1 :b 2}",
    "#{1 2}",
    r#""""#,
    r#""abc""#,
    "(range 3)",
    "(seq [1 2 3])",
    "(map inc [])",
    "(sorted-map :a 1)",
    "(sorted-set 2 1)",
    "(->ParityRecord 1 2)",
    "(transient [1 2])",
    "(transient {:a 1})",
    "(transient #{1})",
    "(object-array [1 2])",
    "(with-meta [1 2] {:m 1})",
    "5",
    ":k",
    "(first {:a 1})",
];

const KEYS: &[&str] = &["0", "1", "-1", ":a", ":x", "nil", "2.0", r#""a""#];

const NUMBERS: &[&str] = &[
    "0",
    "1",
    "-7",
    "3",
    "-1",
    "-9223372036854775808",
    "2.5",
    "-2.0",
    "0.0",
    "##NaN",
    "9223372036854775807",
    r#"(bigint "12345678901234567890")"#,
    "(/ 1 3)",
    "1.5M",
    "nil",
    r#""s""#,
];

const UNARY: &[&str] = &[
    "count",
    "empty?",
    "first",
    "rest",
    "next",
    "seq",
    "peek",
    "pop",
    "vec",
    "keys",
    "vals",
    "reverse",
    "transient",
    "persistent!",
    "nil?",
    "seq?",
    "vector?",
    "map?",
    "number?",
    "string?",
    "keyword?",
    "symbol?",
    "boolean?",
    "int?",
    "str",
    "deref",
    "sort",
    "frequencies",
    "alength",
];

const NUMERIC: &[&str] = &[
    "+",
    "-",
    "*",
    "/",
    "rem",
    "mod",
    "quot",
    "unchecked-add",
    "unchecked-subtract",
    "unchecked-multiply",
    "<",
    ">",
    "<=",
    ">=",
    "=",
    "identical?",
    "not=",
    "max",
    "min",
];

const UNARY_NUMERIC: &[&str] = &[
    "+",
    "*",
    "inc",
    "dec",
    "-",
    "abs",
    "zero?",
    "pos?",
    "neg?",
    "even?",
    "odd?",
    "unchecked-inc",
    "unchecked-dec",
    "unchecked-negate",
    "not",
    "true?",
    "false?",
];

/// Operations taking a function (or other leading argument) and a collection.
const WITH_LEADING: &[(&str, &str)] = &[
    ("map", "vector"),
    ("filter", "some?"),
    ("mapv", "vector"),
    ("filterv", "some?"),
    ("some", "some?"),
    ("every?", "some?"),
    ("keep", "identity"),
    ("remove", "nil?"),
    ("map-indexed", "vector"),
    ("sort-by", "str"),
    ("group-by", "str"),
    ("take", "2"),
    ("drop", "1"),
    ("mapcat", "vector"),
    ("cons", "0"),
    ("zipmap", "[:p :q]"),
    ("apply", "vector"),
    ("reduce", "conj"),
];

/// One operation and every argument list it is called with.
struct Operation {
    name: &'static str,
    params: &'static str,
    cases: Vec<Vec<String>>,
}

fn operations() -> Vec<Operation> {
    let op = |name, params, cases| Operation {
        name,
        params,
        cases,
    };
    let one = |values: &[&str]| -> Vec<Vec<String>> {
        values.iter().map(|a| vec![a.to_string()]).collect()
    };
    let product = |first: &[&str], second: &[&str]| -> Vec<Vec<String>> {
        first
            .iter()
            .flat_map(|a| second.iter().map(|b| vec![a.to_string(), b.to_string()]))
            .collect()
    };

    let mut operations = Vec::new();
    for &name in UNARY {
        operations.push(op(name, "a", one(COLLECTIONS)));
    }
    for name in ["get", "contains?", "dissoc", "disj", "nth", "aget"] {
        operations.push(op(name, "a b", product(COLLECTIONS, KEYS)));
    }
    for name in ["conj", "conj!"] {
        let items = ["9", "[:z 1]", "{:q 2}", "nil"];
        operations.push(op(name, "a b", product(COLLECTIONS, &items)));
    }
    for name in ["assoc", "assoc!", "update", "assoc-in"] {
        let value = if name == "update" { "identity" } else { "9" };
        let mut cases = product(COLLECTIONS, KEYS);
        for case in &mut cases {
            if name == "assoc-in" {
                case[1] = format!("[{}]", case[1]);
            }
            case.push(value.to_string());
        }
        operations.push(op(name, "a b c", cases));
    }
    for &name in UNARY_NUMERIC {
        operations.push(op(name, "a", one(NUMBERS)));
    }
    for &name in NUMERIC {
        operations.push(op(name, "a b", product(NUMBERS, NUMBERS)));
    }
    for &(name, leading) in WITH_LEADING {
        operations.push(op(name, "a b", product(&[leading], COLLECTIONS)));
    }
    operations.push(op(
        "repeatedly",
        "a b",
        product(&["2", "0"], &["(constantly 1)"]),
    ));
    let variadic = [
        "+", "-", "*", "/", "<", ">", "<=", ">=", "=", "not=", "max", "min",
    ];
    for name in variadic {
        let triples = [["1", "2", "9"], ["9", "2", "1"], ["2", "9", "1"]];
        let cases = triples
            .iter()
            .map(|t| t.iter().map(|n| n.to_string()).collect())
            .collect();
        operations.push(op(name, "a b c", cases));
    }
    let targets = ["nil", "[0]", "{}", "#{}", "(list)", "5"];
    operations.push(op("into", "a b", product(&targets, COLLECTIONS)));
    operations
}

/// Build the matrix program.  Returns the source and the number of records it
/// must print.
fn builtin_matrix_program(operations: &[Operation]) -> (String, usize) {
    let mut source = String::from(
        r#"
(defrecord ParityRecord [a b])
(defmacro record [label form]
  `(println
     (str ~label "|"
          (try
            (let [v# ~form]
              (str "value|" (if (nil? v#) "nil" (str (type v#) " " (pr-str v#)))))
            (catch Exception e# "error|threw")))))
"#,
    );
    let mut warm_up = String::new();
    let mut run = String::new();
    let mut records = 0;
    for (index, operation) in operations.iter().enumerate() {
        let Operation {
            name,
            params,
            cases,
        } = operation;
        source.push_str(&format!("(defn op{index} [{params}] ({name} {params}))\n"));
        for case in cases.iter().take(2) {
            let args = case.join(" ");
            warm_up.push_str(&format!(
                "  (try (op{index} {args}) (catch Exception e nil))\n"
            ));
        }
        // Small functions keep each compilation unit a manageable size.
        for (chunk, cases) in cases.chunks(100).enumerate() {
            source.push_str(&format!("(defn run{index}-{chunk} []\n"));
            for case in cases {
                let args = case.join(" ");
                let label = format!("({name} {args})").replace('"', "\\\"");
                source.push_str(&format!("  (record \"{label}\" (op{index} {args}))\n"));
                records += 1;
            }
            source.push_str("  nil)\n");
            run.push_str(&format!("(run{index}-{chunk})\n"));
        }
    }
    // Native code is published by a background thread, so warm every operation
    // past the JIT threshold and give the worker time before recording results.
    source.push_str(&format!(
        "(dotimes [_ 20]\n{warm_up}  nil)\n(Thread/sleep 5000)\n{run}"
    ));
    (source, records)
}

/// Report the cases where `actual` differs from the tree walker.
fn assert_matches_tree_walk(
    tier: Tier,
    tree: &BTreeMap<String, Outcome>,
    actual: &BTreeMap<String, Outcome>,
) {
    let differences: Vec<String> = tree
        .iter()
        .filter(|(case, expected)| actual.get(*case) != Some(expected))
        .map(|(case, expected)| {
            format!(
                "{case}\n    tree-walk: {expected:?}\n    {}: {:?}",
                tier.name(),
                actual.get(case)
            )
        })
        .collect();
    assert!(
        differences.is_empty(),
        "{} diverged from tree-walk in {} of {} cases; first 40:\n{}",
        tier.name(),
        differences.len(),
        tree.len(),
        differences[..differences.len().min(40)].join("\n")
    );
}

#[test]
fn builtins_match_across_all_execution_tiers_for_every_argument_type() {
    let operations = operations();
    let (program, expected) = builtin_matrix_program(&operations);
    let temp = tempfile::tempdir().expect("temporary harness directory");
    let script = temp.path().join("builtin_parity.cljrs");
    #[cfg(not(feature = "no-gc"))]
    let binary = temp.path().join("builtin_parity_aot");
    std::fs::write(&script, program).expect("write builtin matrix");

    let tree = parse_records(Tier::TreeWalk, &run_cli(&script, Tier::TreeWalk));
    assert_eq!(tree.len(), expected, "tree-walk lost records");

    let eager_ir = parse_records(Tier::EagerIr, &run_cli(&script, Tier::EagerIr));
    assert_matches_tree_walk(Tier::EagerIr, &tree, &eager_ir);

    let jit_output = run_cli(&script, Tier::Jit);
    let compiled = String::from_utf8_lossy(&jit_output.stderr)
        .matches("compiled  arity_id=")
        .count();
    assert!(
        compiled >= operations.len(),
        "JIT published {compiled} functions for {} operations; the matrix \
         may have compared interpreted code",
        operations.len()
    );
    assert_matches_tree_walk(Tier::Jit, &tree, &parse_records(Tier::Jit, &jit_output));

    // The record fixture is rejected by the no-GC AOT blacklist.
    #[cfg(not(feature = "no-gc"))]
    {
        let aot = parse_records(Tier::Aot, &run_aot(&script, &binary));
        assert_matches_tree_walk(Tier::Aot, &tree, &aot);
    }
}
