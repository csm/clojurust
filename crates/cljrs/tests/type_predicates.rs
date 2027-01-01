//! `bytes?`, `indexed?`, `inst?`, `inst-ms` and `uri?` answer as they do on the
//! JVM, in every tier.
use std::process::Command;

#[test]
fn type_predicates_agree_across_tiers() {
    let program = r##"
(ns user (:require [clojure.edn :as edn]))

(def date (edn/read-string "#inst \"2020-01-01T00:00:00Z\""))
(def others [nil 1 "x" :k 'java.util.Date {:millis 1}])

(defn check []
  (assert (true? (bytes? (byte-array 2))))
  (assert (false? (bytes? (int-array 2))))
  (assert (not-any? bytes? others))

  (assert (true? (indexed? [1])))
  (assert (true? (indexed? (first {:a 1}))))
  (assert (false? (indexed? '(1))))
  (assert (not-any? indexed? others))

  (assert (true? (inst? date)))
  (assert (= 1577836800000 (inst-ms date)))
  (assert (not-any? inst? others))

  (assert (not-any? uri? (conj others date))))

(dotimes [_ 200] (check))
(println :ok)
"##;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("predicates.cljc");
    std::fs::write(&path, program).unwrap();
    for (jit, ir) in [("0", "0"), ("0", "1"), ("2", "1")] {
        let result = Command::new(env!("CARGO_BIN_EXE_cljrs"))
            .args(["--no-config", "--jit-threshold", jit, "--ir-threshold", ir])
            .arg("run")
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "jit={jit} ir={ir}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), ":ok");
    }
}
