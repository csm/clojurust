//! Object protocol fallback must survive promotion and cache invalidation.
use std::process::Command;

#[test]
fn fallback_and_later_specific_extension_agree_across_tiers() {
    let program = r#"
(defprotocol IFallback (fallback [x]))
(extend-protocol IFallback Object (fallback [x] :object))
(defn invoke-fallback [x] (fallback x))
(loop [n 0] (when (< n 10000) (assert (= :object (invoke-fallback 1))) (recur (inc n))))
(extend-protocol IFallback Long (fallback [x] :long) nil (fallback [x] :nil))
(loop [n 0] (when (< n 10000) (assert (= :long (invoke-fallback 1))) (recur (inc n))))
(assert (= :nil (fallback nil)))
(assert (satisfies? IFallback "x"))
(println :ok)
"#;
    let path =
        std::env::temp_dir().join(format!("cljrs-protocol-object-{}.cljc", std::process::id()));
    std::fs::write(&path, program).unwrap();
    for (jit, ir) in [("0", "0"), ("0", "1"), ("2", "1")] {
        let result = Command::new(env!("CARGO_BIN_EXE_cljrs"))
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
            result.status.success(),
            "jit={jit} ir={ir}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), ":ok");
    }
    std::fs::remove_file(path).unwrap();
}
