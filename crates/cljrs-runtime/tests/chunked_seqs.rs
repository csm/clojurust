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

#[test]
fn a_chunked_seq_behaves_like_any_seq() {
    // `s` starts part-way into a chunk and spans a chunk boundary.
    let check = |expr: &str, expected: &str| {
        let src = format!("(let [s (rest (seq (vec (range 34))))] {expr})");
        assert_eq!(shows(&src), expected, "{expr}");
    };
    let items: Vec<String> = (1..34).map(|i| i.to_string()).collect();
    let printed = format!("({})", items.join(" "));
    check("s", &printed);
    check(
        "[(seq? s) (list? s) (coll? s) (sequential? s)]",
        "[true false true true]",
    );
    check(
        "[(first s) (second s) (nth s 32) (count s) (empty? s)]",
        "[1 2 33 33 false]",
    );
    check(
        "[(= s (range 1 34)) (= (range 1 34) s) (= s (vec s))]",
        "[true true true]",
    );
    check("(get {(vec (range 1 34)) :found} s)", ":found");
    check(
        "[(first (cons 0 s)) (first (conj s 0)) (count (conj s 0))]",
        "[0 0 34]",
    );
    check("(count (into s [:a :b]))", "35");
    check("[(reduce + s) (apply + s) (last s)]", "[561 561 33]");
    check("(let [[a b & more] s] [a b (first more)])", "[1 2 3]");
    check("(count (vec (concat s s)))", "66");
    check("(first (reverse s))", "33");
    check("(= (not-empty s) s)", "true");
}

#[test]
fn a_seq_with_a_nil_head_is_not_empty() {
    assert_eq!(
        shows("[(empty? (seq [nil])) (empty? (cons nil (lazy-seq nil)))]"),
        "[false false]"
    );
}

#[test]
fn not_empty_accepts_every_kind_of_seq() {
    assert_eq!(
        shows("[(not-empty (rest [1 2])) (not-empty (map inc [1])) (not-empty (map inc []))]"),
        "[(2) (2) nil]"
    );
}

#[test]
fn a_macro_can_return_a_chunked_seq_as_code() {
    assert_eq!(shows("(do (defmacro m [] (seq ['+ 1 2])) (m))"), "3");
}
