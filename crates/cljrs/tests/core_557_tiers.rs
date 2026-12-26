//! Issue #557: exercise core behavior after promotion through every runtime tier.
use std::process::Command;

const PROGRAM: &str = r#"
(require '[clojure.walk :as walk])
(defn check []
  (let [a (atom 0) hits (atom []) m (with-meta {:a 1} {:tag true})]
    (add-watch a :w (fn [_ _ old new] (swap! hits conj [old new])))
    (when-not (and (= #{0 1 2} (set (concat [0] #{1 2})))
                   (= -2 (-' 2)) (= 3 (condp + 1 1 :>> inc :miss))
                   (= 3 (as-> 0 x (inc x) (* x 3)))
                   (= '() (sort [])) (= '() (sort-by identity []))
                   (= {:tag true} (meta (update-keys m identity)))
                   (= {:tag true} (meta (walk/postwalk identity (with-meta '(1 2) {:tag true}))))
                   (= [1 3 6] (vec (reductions + [1 2 3])))
                   (= [1 2 3] (vec (lazy-cat [1] [2 3])))
                   (= [0 1] (reset-vals! a 1)) (= [1 2] (swap-vals! a inc))
                   (= [[0 1] [1 2]] @hits)
                   (= [-4 -1 0 1 2 0 4503599627370497] (mapv Math/round [-4.5 -1.5 -0.5 0.5 1.5 0.49999999999999994 4503599627370497.0])))
      (throw (ex-info "regression" {})))))
(dotimes [_ 30] (check))
(println "ok")
"#;

#[test]
fn core_semantics_across_tiers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("core.cljc");
    std::fs::write(&path, PROGRAM).unwrap();
    for (jit, ir) in [("0", "0"), ("0", "1"), ("2", "1")] {
        let output = Command::new(env!("CARGO_BIN_EXE_cljrs"))
            .args([
                "--no-config",
                "--jit-threshold",
                jit,
                "--ir-threshold",
                ir,
                "run",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "jit={jit} ir={ir}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ok");
    }
}
