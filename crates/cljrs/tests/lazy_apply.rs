//! Issue #557: `apply` realizes only as much of its final argument as choosing
//! an arity needs, in every execution tier.
//!
//! The checks live in `tests/fixtures/lazy_apply.cljc`. The failure mode is
//! often a hang, so the child process is killed after a deadline.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/lazy_apply.cljc"
);

fn run_tier(jit_threshold: &str, ir_threshold: &str) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cljrs"))
        .args(["--no-config", "--jit-threshold", jit_threshold])
        .args(["--ir-threshold", ir_threshold, "run", FIXTURE])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cljrs");

    // Drain both pipes while waiting so a chatty child cannot block.
    let drain = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text);
            text
        })
    };
    let stdout = drain(Box::new(child.stdout.take().unwrap()));
    let stderr = drain(Box::new(child.stderr.take().unwrap()));

    let deadline = Instant::now() + Duration::from_secs(240);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break Some(status);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let stdout = stdout.join().unwrap();
    let stderr = stderr.join().unwrap();
    assert!(
        status.is_some_and(|s| s.success()) && stdout.trim() == "done",
        "status {status:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn lazy_apply_tree_walker() {
    run_tier("0", "0");
}

#[test]
fn lazy_apply_ir_interpreter() {
    run_tier("0", "1");
}

#[test]
fn lazy_apply_jit() {
    run_tier("2", "1");
}
