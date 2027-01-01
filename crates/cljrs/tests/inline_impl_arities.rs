//! A datatype form writes one body per arity under a repeated method name.
//! Every body stays callable, in every tier.
use std::process::{Command, Output};

fn run(program: &str, jit: &str, ir: &str) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("arities.cljc");
    std::fs::write(&path, program).unwrap();
    Command::new(env!("CARGO_BIN_EXE_cljrs"))
        .args(["--no-config", "--jit-threshold", jit, "--ir-threshold", ir])
        .arg("run")
        .arg(&path)
        .output()
        .unwrap()
}

#[test]
fn each_body_of_a_repeated_method_is_an_arity() {
    let program = r#"
(ns other.shapes)
(defprotocol Area (area [this] [this scale]))

(ns user)
(defprotocol Area (area [this] [this scale] [this scale unit]))

(defrecord Rec [n]
  Area
  (area [_] n)
  (area [_ scale] (* n scale))
  (area [_ scale unit] [(* n scale) unit]))

(deftype Typ [n]
  Area
  (area [_ scale unit] [(* n scale) unit])
  (area [_ scale] (* n scale))
  (area [_] n))

(defn reified [n]
  (reify Area
    (area [_] n)
    (area [_ scale] (* n scale))
    (area [_ scale unit] [(* n scale) unit])))

;; Two protocols with the same name do not share a method.
(defrecord Both []
  Area
  (area [_] :user)
  other.shapes/Area
  (area [_] :other)
  (area [_ scale] [:other scale]))

(defn check [x]
  (assert (= 3 (area x)))
  (assert (= 6 (area x 2)))
  (assert (= [6 :cm] (area x 2 :cm))))

(dotimes [_ 500]
  (check (->Rec 3))
  (check (->Typ 3))
  (check (reified 3))
  (assert (= :user (area (->Both))))
  (assert (= :other (other.shapes/area (->Both))))
  (assert (= [:other 2] (other.shapes/area (->Both) 2))))
(println :ok)
"#;
    for (jit, ir) in [("0", "0"), ("0", "1"), ("2", "1")] {
        let result = run(program, jit, ir);
        assert!(
            result.status.success(),
            "jit={jit} ir={ir}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), ":ok");
    }
}

#[test]
fn an_arity_error_names_the_method() {
    let program = r#"
(defprotocol Area (area [this] [this scale]))
(defrecord Rec [n] Area (area [_] n))
(deftype Typ [n] Area (area [_] n))
(def reified (reify Area (area [_] 1)))

(defn message [x]
  (try (area x 2) (catch Exception e (ex-message e))))

(dotimes [_ 100]
  (doseq [x [(->Rec 3) (->Typ 3) reified]]
    (area x)
    (assert (re-find #"\barea\b" (message x)) (message x))))
(println :ok)
"#;
    for (jit, ir) in [("0", "0"), ("0", "1"), ("2", "1")] {
        let result = run(program, jit, ir);
        assert!(
            result.status.success(),
            "jit={jit} ir={ir}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), ":ok");
    }
}

#[test]
fn two_bodies_of_one_arity_are_an_error() {
    let program = r#"
(defprotocol P (m [this]))
(reify P (m [_] 1) (m [_] 2))
"#;
    let result = run(program, "0", "0");
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("method m has two bodies with the same arity"),
        "{stderr}"
    );
}
