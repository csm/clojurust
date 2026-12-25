//! Issue #557: the reported reproductions of namespace-alias calls inside
//! mapped functions, run through the real CLI with early JIT promotion.

use std::process::Command;

fn run_jit(src: &str) -> String {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("main.cljc");
    std::fs::write(&path, src).expect("write script");
    let output = Command::new(env!("CARGO_BIN_EXE_cljrs"))
        .args(["--no-config", "--jit-threshold", "2", "--ir-threshold", "1"])
        .arg("run")
        .arg(&path)
        .output()
        .expect("spawn cljrs");
    assert!(
        output.status.success(),
        "cljrs exited with {:?}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf8 stdout")
}

fn repro(lib: &str, call: &str) -> String {
    format!(
        "(ns pressure.min (:require [{lib} :as s]))
         (defn f [parts] (map (fn [x] {call}) parts))
         (loop [i 0 result nil]
           (if (< i 3000)
             (recur (inc i) (doall (f [\"abc  \"])))
             (prn result)))"
    )
}

#[test]
fn string_alias_in_a_mapped_fn() {
    let out = run_jit(&repro("clojure.string", "(s/trimr x)"));
    assert_eq!(out.trim(), "(\"abc\")");
}

#[test]
fn set_alias_in_a_mapped_fn() {
    let out = run_jit(&repro("clojure.set", "(s/union #{x} #{x})"));
    assert_eq!(out.trim(), "(#{\"abc  \"})");
}
