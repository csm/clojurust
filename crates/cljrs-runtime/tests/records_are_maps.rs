//! A `defrecord` instance is a map; a `deftype` or `reify` instance is not.
//!
//! Every expected value is the one that Clojure 1.12 gives. Each row runs as a
//! top-level form and in a function that is hot enough to run from IR, because
//! the two paths have their own `map?`, `conj` and `dissoc`.

use cljrs_reader::Parser;
use cljrs_runtime::env::env::Env;
use cljrs_value::Value;

const TYPES: &str = "
    (defprotocol P (pm [_]))
    (defrecord R [a b])
    (defrecord E [])
    (deftype T [x])
    (def r (->R 1 2))
    (def e (->E))
    (def t (->T 1))
    (def x (reify P (pm [_] 1)))";

fn user_env() -> Env {
    // Process-wide, and harmless to the rows that run at the top level.
    cljrs_runtime::tiered::force_eager_lowering();
    let globals = cljrs_runtime::Runtime::builder()
        .execution_mode(cljrs_runtime::ExecutionMode::TieredNoJit)
        .build()
        .expect("runtime")
        .into_globals();
    let mut env = Env::new(globals, "user");
    eval(TYPES, &mut env);
    env
}

fn eval(src: &str, env: &mut Env) -> String {
    let mut parser = Parser::new(src.to_string(), "<test>".to_string());
    let mut result = Value::Nil;
    for form in parser.parse_all().expect("parse") {
        result = match cljrs_runtime::interp::eval::eval(&form, env) {
            Ok(value) => value,
            Err(error) => return format!("error: {error}"),
        };
    }
    match result {
        Value::Str(s) => s.get().clone(),
        other => other.type_name().to_string(),
    }
}

/// Check `(pr-str form)` for each row in both tiers.
fn check(rows: &[(&str, &str)]) {
    let mut env = user_env();
    for (form, expected) in rows {
        assert_eq!(
            eval(&format!("(pr-str {form})"), &mut env),
            *expected,
            "{form}"
        );
        let hot = format!(
            "(defn f [r e t x] {form})
             (dotimes [_ 200] (f r e t x))
             (pr-str (f r e t x))"
        );
        assert_eq!(eval(&hot, &mut env), *expected, "{form} in a hot function");
    }
}

#[test]
fn the_predicates_tell_a_record_from_the_other_two() {
    check(&[
        ("(mapv map? [r t x])", "[true false false]"),
        ("(mapv coll? [r t x])", "[true false false]"),
        ("(mapv record? [r t x])", "[true false false]"),
        ("(mapv associative? [r t x])", "[true false false]"),
        ("(mapv counted? [r t x])", "[true false false]"),
        ("(mapv seqable? [r t x])", "[true false false]"),
        ("[(map? r) (map? t) (map? x)]", "[true false false]"),
        ("(mapv sequential? [r t x])", "[false false false]"),
        ("(record? (with-meta r {:k 1}))", "true"),
        ("(record? {:a 1})", "false"),
        ("(record? (new R 1 2))", "true"),
        ("(record? (assoc r :a 2))", "true"),
    ]);
}

#[test]
fn conj_adds_entries_and_keeps_the_type() {
    check(&[
        ("(conj r [:c 3])", "#user.R{:a 1, :b 2, :c 3}"),
        ("(conj r {:c 3 :a 0})", "#user.R{:a 0, :b 2, :c 3}"),
        ("(conj r nil)", "#user.R{:a 1, :b 2}"),
        ("(conj r (first {:a 9}))", "#user.R{:a 9, :b 2}"),
        ("(conj r (->R 5 6))", "#user.R{:a 5, :b 6}"),
        ("(conj {:z 1} r)", "{:z 1, :a 1, :b 2}"),
        ("(conj {:a 1} nil)", "{:a 1}"),
        ("(into r {:a 7})", "#user.R{:a 7, :b 2}"),
        ("(into {} r)", "{:a 1, :b 2}"),
        ("(into {} [r {:c 3 :d 4}])", "{:a 1, :b 2, :c 3, :d 4}"),
        ("(merge r {:a 5})", "#user.R{:a 5, :b 2}"),
        ("(merge {:z 1} r)", "{:z 1, :a 1, :b 2}"),
        ("(merge r nil)", "#user.R{:a 1, :b 2}"),
        ("(merge nil r)", "{:a 1, :b 2}"),
        ("(merge-with + r {:a 5})", "#user.R{:a 6, :b 2}"),
        ("(meta (conj (with-meta r {:k 1}) [:a 2]))", "{:k 1}"),
    ]);
}

#[test]
fn dissoc_of_a_declared_field_gives_a_map() {
    check(&[
        ("(dissoc r :a)", "{:b 2}"),
        ("(dissoc (assoc r :c 3) :c)", "#user.R{:a 1, :b 2}"),
        ("(dissoc (assoc r :c 3) :c :b)", "{:a 1}"),
        ("(dissoc r :zz)", "#user.R{:a 1, :b 2}"),
        ("(dissoc r :other/a)", "#user.R{:a 1, :b 2}"),
        ("(dissoc r)", "#user.R{:a 1, :b 2}"),
        ("(meta (dissoc (with-meta r {:k 1}) :a))", "{:k 1}"),
    ]);
}

#[test]
fn the_readers_of_a_map_read_a_record() {
    check(&[
        ("(keys r)", "(:a :b)"),
        ("(vals r)", "(1 2)"),
        ("(keys e)", "nil"),
        ("(vals (with-meta r {:k 1}))", "(1 2)"),
        ("(select-keys r [:a :zz])", "{:a 1}"),
        ("(find r :a)", "[:a 1]"),
        ("(find r :zz)", "nil"),
        ("(contains? r :a)", "true"),
        ("(contains? r :zz)", "false"),
        ("(vec r)", "[[:a 1] [:b 2]]"),
        ("(= #{[:a 1] [:b 2]} (set r))", "true"),
        ("(zipmap (keys r) (vals r))", "{:a 1, :b 2}"),
        ("(interleave r [1 2])", "([:a 1] 1 [:b 2] 2)"),
        ("(update-vals r inc)", "{:a 2, :b 3}"),
        ("(mapv empty? [r e])", "[false true]"),
        ("(not-empty r)", "#user.R{:a 1, :b 2}"),
        ("(not-empty e)", "nil"),
        ("(= r {:a 1 :b 2})", "false"),
        ("(= {:a 1 :b 2} r)", "false"),
    ]);
}

#[test]
fn map_constructor_gives_nil_to_a_missing_field() {
    check(&[
        ("(map->R {:a 1 :c 2})", "#user.R{:a 1, :b nil, :c 2}"),
        ("(map->R {})", "#user.R{:a nil, :b nil}"),
        ("(= (map->R {:a 1}) (->R 1 nil))", "true"),
    ]);
}

#[test]
fn a_record_has_no_empty_one() {
    let mut env = user_env();
    let result = eval("(empty r)", &mut env);
    assert!(result.starts_with("error: "), "{result}");
    assert!(result.contains("Can't create empty: user.R"), "{result}");
}

#[test]
fn a_deftype_instance_does_not_take_entries() {
    let mut env = user_env();
    for form in ["(conj t [:x 2])", "(dissoc t :x)", "(keys t)", "(vec t)"] {
        let result = eval(form, &mut env);
        assert!(result.starts_with("error: "), "{form} gave {result}");
    }
}
