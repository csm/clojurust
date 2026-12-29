//! `cljrs eval` and `cljrs repl` print a result after evaluation returned.
//! Printing realizes a lazy result, so an error in it surfaces only there; it
//! must be reported like any other, not end the process with a panic.

use std::io::Write;
use std::process::{Command, Output, Stdio};

fn cljrs() -> Command {
    Command::new(env!("CARGO_BIN_EXE_cljrs"))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn eval(expr: &str) -> Output {
    cljrs().args(["eval", expr]).output().expect("run cljrs")
}

#[test]
fn eval_reports_an_error_raised_while_printing() {
    let out = eval("(map #(/ 1 %) [1 0])");
    let stderr = text(&out.stderr);
    assert!(!out.status.success());
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
    assert!(stderr.contains("zero"), "stderr: {stderr}");
    assert_eq!(text(&out.stdout), "");
}

#[test]
fn eval_reports_an_exception_whose_data_cannot_be_printed() {
    let out = eval("(throw (ex-info \"bad data\" {:xs (map #(/ 1 %) [0])}))");
    let stderr = text(&out.stderr);
    assert!(!out.status.success());
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
    assert!(stderr.contains("bad data"), "stderr: {stderr}");
}

#[test]
fn eval_prints_a_lazy_result() {
    let out = eval("(map inc [1 2])");
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "(2 3)\n");
}

#[test]
fn the_repl_goes_on_after_a_result_that_cannot_be_printed() {
    let mut repl = cljrs()
        .arg("repl")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the repl");
    repl.stdin
        .take()
        .expect("stdin")
        .write_all(b"(map #(/ 1 %) [1 0])\n(str \"still \" \"here\")\n:quit\n")
        .expect("write to the repl");
    let out = repl.wait_with_output().expect("wait for the repl");
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(
        format!("{stdout}{stderr}").contains("zero"),
        "the error is not reported: {stdout}{stderr}"
    );
    assert!(stdout.contains("still here"), "stdout: {stdout}");
}
