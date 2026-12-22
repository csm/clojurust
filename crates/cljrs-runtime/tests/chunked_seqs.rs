//! Chunked seqs (issue #555): vectors and integer ranges are chunked in runs
//! of 32, and the seq functions preserve chunks, as on the JVM.

use std::sync::Arc;

use cljrs_reader::Parser;
use cljrs_runtime::env::env::{Env, GlobalEnv};
use cljrs_value::Value;

fn make_env() -> (Arc<GlobalEnv>, Env) {
    let globals = cljrs_runtime::Runtime::builder()
        .execution_mode(cljrs_runtime::ExecutionMode::TreeWalk)
        .build()
        .expect("runtime")
        .into_globals();
    let env = Env::new(globals.clone(), "user");
    (globals, env)
}

fn eval_fresh(src: &str) -> Result<Value, String> {
    let (_, mut env) = make_env();
    let mut parser = Parser::new(src.to_string(), "<test>".to_string());
    let forms = parser.parse_all().map_err(|e| format!("parse: {e:?}"))?;
    let mut result = Value::Nil;
    for form in forms {
        result = cljrs_runtime::interp::eval::eval(&form, &mut env)
            .map_err(|e| format!("eval: {e:?}"))?;
    }
    Ok(result)
}

/// Evaluate and render with `pr-str`, so a whole sequence is one comparison.
fn shows(src: &str) -> String {
    let wrapped = format!("(pr-str {src})");
    match eval_fresh(&wrapped).unwrap_or_else(|e| panic!("{src}\n{e}")) {
        Value::Str(s) => s.get().clone(),
        other => panic!("{src}: expected a string, got {other:?}"),
    }
}

/// Calls of the mapping function `f` after taking the first element.
fn calls(seq: &str) -> String {
    shows(&format!(
        "(let [n (atom 0)
               f (fn [x] (swap! n inc) x)]
           (first {seq})
           @n)"
    ))
}

#[test]
fn chunked_sources_realize_one_chunk() {
    for seq in [
        "(map f (range 100))",
        "(map f (vec (range 100)))",
        "(map f (map identity (range 100)))",
        "(filter f (range 100))",
        "(remove (comp not f) (range 100))",
        "(keep f (range 100))",
        "(map-indexed (fn [_ x] (f x)) (range 100))",
        "(keep-indexed (fn [_ x] (f x)) (range 100))",
        "(for [x (range 100)] (f x))",
        "(for [y [1 2] x (range 100)] (f x))",
        "(map f (concat (range 40) (range 40)))",
    ] {
        assert_eq!(calls(seq), "32", "{seq}");
    }
}

#[test]
fn unchunked_sources_stay_one_at_a_time() {
    for seq in ["(map f (range))", "(map f (apply list (range 100)))"] {
        assert_eq!(calls(seq), "1", "{seq}");
    }
}

#[test]
fn chunk_primitives_split_a_seq() {
    assert_eq!(
        shows(
            "(let [s (seq (vec (range 70)))]
               [(chunked-seq? s) (count (chunk-first s)) (first (chunk-rest s))
                (first (chunk-next s)) (chunked-seq? (list 1))])"
        ),
        "[true 32 32 32 false]"
    );
    assert_eq!(
        shows(
            "(let [b (chunk-buffer 2)]
               (chunk-append b 1)
               (chunk-append b 2)
               (chunk-cons (chunk b) (list 3)))"
        ),
        "(1 2 3)"
    );
}

#[test]
fn chunked_seqs_keep_their_values() {
    assert_eq!(shows("(reduce + (map inc (range 1000)))"), "500500");
    assert_eq!(shows("(= (seq (vec (range 100))) (range 100))"), "true");
    assert_eq!(
        shows("[(seq []) (rest [1]) (next [1]) (rest [1 2 3])]"),
        "[nil () nil (2 3)]"
    );
    assert_eq!(
        shows("[(range 0 10 3) (range 10 0 -3) (range 0.0 1.0 0.5)]"),
        "[(0 3 6 9) (10 7 4 1) (0.0 0.5)]"
    );
    // The next element past the end would overflow a long.
    assert_eq!(
        shows("(range 9223372036854775800 9223372036854775807 5)"),
        "(9223372036854775800 9223372036854775805)"
    );
    // A long run of chunks that filter everything out.
    assert_eq!(shows("(first (filter #{99999} (range 100000)))"), "99999");
}

#[test]
fn keep_and_keep_indexed_are_lazy() {
    assert_eq!(shows("(take 3 (keep identity (range)))"), "(0 1 2)");
    assert_eq!(
        shows("(take 2 (keep-indexed (fn [i _] i) (range)))"),
        "(0 1)"
    );
}
