//! Phase 10.4 milestone — a *single-call* hot `loop`/`recur` promotes to
//! native code mid-run via OSR (on-stack replacement).
//!
//! Invocation-count tiering can never promote this shape: the function is
//! called exactly once and never returns to re-dispatch.  The loop back-edge
//! counter must trip instead, the JIT worker compiles an OSR-entry variant in
//! the background, and the Tier-1 interpreter transfers its register file into
//! the native frame at a loop-header entry — all observable through
//! `-X debug:jit` and, above all, through a correct final result.

use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

struct Run {
    stdout: String,
    stderr: String,
}

fn run_jit(src: &str) -> Run {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "cljrs_osr_promotion_{}_{nanos}_{seq}.cljrs",
        std::process::id()
    ));
    std::fs::write(&path, src).expect("write script");

    let output = Command::new(env!("CARGO_BIN_EXE_cljrs"))
        .args(["--jit-threshold", "100", "-X", "debug:jit", "run"])
        .arg(&path)
        .env("CLJRS_EAGER_LOWER", "1")
        .output()
        .expect("spawn cljrs");

    let _ = std::fs::remove_file(&path);

    assert!(
        output.status.success(),
        "cljrs exited with {:?}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Run {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn single_call_hot_loop_promotes_mid_run() {
    // One call, two million back-edges.  The OSR threshold follows
    // --jit-threshold (100), so the loop gets hot almost immediately and has
    // ample iterations left for the background compile to land mid-run.
    let src = r#"
        (defn sum-below [n]
          (loop [i 0 acc 0]
            (if (< i n)
              (recur (+ i 1) (+ acc i))
              acc)))
        (println "sum=" (sum-below 2000000))
    "#;

    let run = run_jit(src);

    // Correctness first: 0+1+…+1999999 = 1999999000000, whichever tier
    // finished the loop.
    assert!(
        run.stdout.contains("sum= 1999999000000"),
        "wrong loop result; stdout:\n{}\nstderr:\n{}",
        run.stdout,
        run.stderr
    );

    // The back-edge counter must have requested OSR compilation…
    assert!(
        run.stderr.contains("osr enqueue"),
        "loop never tripped the back-edge counter; stderr:\n{}",
        run.stderr
    );
    // …the worker must have compiled and published the OSR entry…
    assert!(
        run.stderr.contains("osr compiled"),
        "OSR entry was not compiled; stderr:\n{}",
        run.stderr
    );
    // …and the interpreter must have transferred into native code mid-run.
    assert!(
        run.stderr.contains("osr entering native code"),
        "interpreter never transferred into the OSR frame; stderr:\n{}",
        run.stderr
    );
}

#[test]
fn hot_loop_with_unused_header_value_still_promotes() {
    let src = r#"
        (defn sum-with-unused [n]
          (loop [i 0 acc 0 unused 123]
            (if (< i n)
              (recur (+ i 1) (+ acc i) 42)
              acc)))
        (println "sum=" (sum-with-unused 2000000))
    "#;
    let run = run_jit(src);
    assert!(run.stdout.contains("sum= 1999999000000"), "{}", run.stdout);
    assert!(
        run.stderr.contains("osr entering native code"),
        "{}",
        run.stderr
    );
}

/// Issue #557: a loop keeping more than eight values live (ten loop variables,
/// twelve locals and the bound) still enters native code.
#[test]
fn hot_loop_with_many_live_locals_promotes() {
    let src = r#"
        (defn busy [n]
          (let [k0 (+ n 0) k1 (+ n 1) k2 (+ n 2) k3 (+ n 3) k4 (+ n 4) k5 (+ n 5) k6 (+ n 6) k7 (+ n 7) k8 (+ n 8) k9 (+ n 9) k10 (+ n 10) k11 (+ n 11)]
            (loop [i 0 v0 0 v1 1 v2 2 v3 3 v4 4 v5 5 v6 6 v7 7 v8 8 v9 9]
              (if (< i n)
                (recur (+ i 1) (+ v0 1) (+ v1 1) (+ v2 1) (+ v3 1) (+ v4 1) (+ v5 1) (+ v6 1) (+ v7 1) (+ v8 1) (+ v9 1))
                (+ i v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 k0 k1 k2 k3 k4 k5 k6 k7 k8 k9 k10 k11)))))
        (println "sum=" (busy 2000000))
    "#;
    let run = run_jit(src);
    // i = 2000000, v sum = 10i + 45, k sum = 12n + 66.
    assert!(run.stdout.contains("sum= 46000111"), "{}", run.stdout);
    let live_ins: usize = run
        .stderr
        .split("osr entering native code (")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        .unwrap_or_else(|| panic!("never entered native code:\n{}", run.stderr));
    assert!(live_ins > 20, "only {live_ins} live-ins:\n{}", run.stderr);
}
