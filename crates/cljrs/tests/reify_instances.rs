//! Two instances of one `reify` form are independent objects: each keeps the
//! locals it closed over and equals only itself, in every execution tier.
//!
//! The checks live in `tests/fixtures/reify_instances.cljc`, which also runs on
//! JVM Clojure.

use std::process::Command;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/reify_instances.cljc"
);

#[test]
fn reify_instances_are_independent() {
    for (jit, ir) in [("0", "0"), ("0", "1"), ("2", "1")] {
        let result = Command::new(env!("CARGO_BIN_EXE_cljrs"))
            .args(["--no-config", "--jit-threshold", jit])
            .args(["--ir-threshold", ir, "run", FIXTURE])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "jit={jit} ir={ir}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "done");
    }
}
