//! Values already evaluated for a `recur` must stay rooted while the later
//! arguments run, or a collection in one frees an earlier one.

#![cfg(not(feature = "no-gc"))]

use std::process::Command;

/// The first `recur` argument is a lazy seq returned by a call; evaluating the
/// second one allocates enough to collect many times over.
const PROGRAM: &str = r#"
(defn tree [d] (if (zero? d) [nil nil] [(tree (dec d)) (tree (dec d))]))
(defn lazy [n] (map (fn [x] (+ x n)) [1 2 3]))
(loop [i 0 sq (lazy 0) t 0]
  (if (< i 1500)
    (do (when-not (= (vec sq) [(+ 1 (max 0 (dec i))) (+ 2 (max 0 (dec i))) (+ 3 (max 0 (dec i)))])
          (println "corrupt" i))
        (recur (inc i) (lazy i) (count (tree 6))))
    (println (vec sq) t)))
"#;

fn run(jit_threshold: &str, envs: &[(&str, &str)]) {
    let file = std::env::temp_dir().join(format!(
        "cljrs_recur_rooting_{}_{jit_threshold}_{}.cljrs",
        std::process::id(),
        envs.len()
    ));
    std::fs::write(&file, PROGRAM).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cljrs"))
        .args(["--jit-threshold", jit_threshold, "run"])
        .arg(&file)
        .env("CLJRS_MEMORY_SOFT_LIMIT_MB", "8")
        .envs(envs.iter().copied())
        .output()
        .expect("run cljrs");
    let _ = std::fs::remove_file(&file);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "[1500 1501 1502] 2"
    );
}

#[test]
fn tree_walker_roots_recur_arguments() {
    run("0", &[("CLJRS_NO_IR", "1")]);
}

#[test]
fn compiled_tiers_keep_recur_arguments_alive() {
    run("20", &[]);
}
