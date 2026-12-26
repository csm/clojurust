//! `(new Name args…)` and `(Name. args…)` build records and deftypes in every
//! execution tier (issue #557).
use std::path::Path;
use std::process::Command;

const TIERS: [(&str, &str); 3] = [("0", "0"), ("0", "1"), ("2", "1")];

const SHAPES: &str = r#"
(ns ctor.shapes)

(defprotocol Wrap
  (wrap [this])
  (wrap-qualified [this]))

(defrecord Box [value]
  Wrap
  (wrap [this] (Box. this))
  (wrap-qualified [_] (new ctor.shapes.Box value)))

(deftype Cell [a ^:unsynchronized-mutable b]
  Wrap
  (wrap [_] (set! b (inc b)) b)
  (wrap-qualified [_] (ctor.shapes.Cell. a b)))

(defmacro boxed [x] `(Box. ~x))
(defmacro boxed-new [x] `(new Box ~x))
"#;

const OTHER: &str = r#"
(ns ctor.other)
(defrecord Box [value extra])
"#;

const MAIN: &str = r#"
(ns ctor.main
  (:require [ctor.shapes :as s :refer [Box boxed boxed-new]]
            [ctor.other :as o]))

(defrecord Local [x y])
(defrecord Empty [])

(defn check []
  (assert (= (s/->Box 42) (new Box 42)))
  (assert (= (s/->Box 42) (Box. 42)))
  (assert (= 42 (:value (Box. 42))))
  (assert (= (s/->Box 42) (new s/Box 42)))
  (assert (= (s/->Box 42) (s/Box. 42)))
  (assert (= (s/->Box 42) (new ctor.shapes.Box 42)))
  (assert (= (s/->Box 42) (ctor.shapes.Box. 42)))
  (assert (= (o/->Box 1 2) (o/Box. 1 2)))
  (assert (= (o/->Box 1 2) (ctor.other.Box. 1 2)))
  (assert (not= (Box. 1) (o/Box. 1 nil)))
  (assert (instance? Box (Box. 1)))
  (assert (= (->Local 1 2) (Local. 1 2)))
  (assert (= (->Local 1 2) (new Local 1 2)))
  (assert (= (->Empty) (Empty.)))
  (assert (= (s/->Box 7) (boxed 7)))
  (assert (= (s/->Box 7) (boxed-new 7)))
  (assert (= (s/->Box 7) (:value (s/wrap (s/->Box 7)))) "inline method")
  (assert (= (s/->Box 7) (s/wrap-qualified (s/->Box 7))))
  (let [c (s/Cell. 1 2)]
    (assert (= 3 (s/wrap c)) "mutable field")
    (assert (= 4 (s/wrap (s/wrap-qualified c)))))
  (assert (= [(s/->Box 1) (s/->Box 2)] (mapv (fn [v] (Box. v)) [1 2])))
  true)

(defn message [f]
  (try (f) "no error" (catch Exception e (str e))))

(defn check-messages []
  (assert (clojure.string/includes? (message #(Box. 1 2)) "rity") (message #(Box. 1 2)))
  (assert (clojure.string/includes? (message #(new Box)) "rity"))
  (assert (= "boom" (ex-message (Exception. "boom"))))
  (assert (= "boom" (ex-message (new Exception "boom"))))
  (assert (= "boom" (ex-message (java.lang.Exception. "boom"))))
  true)

;; A real local or var whose name ends in "." is not constructor syntax.
(defrecord Shadowed [x])
(def Shadowed. (fn [x] [:var x]))
(defn check-shadow []
  (assert (= [:var 1] (Shadowed. 1)))
  (assert (= [:local 1] (let [Box. (fn [x] [:local x])] (Box. 1))))
  (assert (= [:param 1] ((fn [Box.] (Box. 1)) (fn [x] [:param x]))))
  (assert (= [:closed 1] (let [Box. (fn [x] [:closed x])
                               f (fn [] (Box. 1))]
                           (f))))
  true)

(assert (= (s/->Box 1) (eval '(ctor.shapes.Box. 1))))
(dotimes [_ 200]
  (check)
  (check-messages)
  (check-shadow))
(println :ok)
"#;

fn run(dir: &Path, file: &str, jit: &str, ir: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cljrs"))
        .args(["--no-config", "--jit-threshold", jit, "--ir-threshold", ir])
        .args(["run", "--src-path"])
        .arg(dir)
        .arg(dir.join(file))
        .output()
        .unwrap()
}

fn assert_all_tiers(dir: &Path, file: &str, expected: &str) {
    for (jit, ir) in TIERS {
        let result = run(dir, file, jit, ir);
        assert!(
            result.status.success(),
            "jit={jit} ir={ir}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&result.stdout).trim(),
            expected,
            "jit={jit} ir={ir}"
        );
    }
}

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in files {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
    dir
}

#[test]
fn constructors_work_across_namespaces_and_tiers() {
    let dir = project(&[
        ("ctor/shapes.cljc", SHAPES),
        ("ctor/other.cljc", OTHER),
        ("main.cljc", MAIN),
    ]);
    assert_all_tiers(dir.path(), "main.cljc", ":ok");
}

#[test]
fn redefining_a_record_changes_its_constructors() {
    let dir = project(&[(
        "main.cljc",
        r#"
(defrecord Box [value])
(defn make [& args] (if (= 1 (count args)) (Box. (first args)) (Box. (first args) (second args))))
(dotimes [_ 100] (assert (= 1 (:value (make 1)))))
(defrecord Box [value extra])
(assert (= 2 (:extra (make 1 2))))
(assert (= (->Box 1 2) (new Box 1 2)))
(println :ok)
"#,
    )]);
    assert_all_tiers(dir.path(), "main.cljc", ":ok");
}

#[test]
fn an_unknown_type_is_a_clear_error() {
    for source in ["(Nope. 1)", "(new Nope 1)", "(defn f [] (Nope. 1)) (f)"] {
        let dir = project(&[("main.cljc", source)]);
        for (jit, ir) in TIERS {
            let result = run(dir.path(), "main.cljc", jit, ir);
            assert!(!result.status.success(), "{source} jit={jit} ir={ir}");
            let err = String::from_utf8_lossy(&result.stderr);
            assert!(err.contains("Nope"), "{source} jit={jit} ir={ir}: {err}");
        }
    }
}
