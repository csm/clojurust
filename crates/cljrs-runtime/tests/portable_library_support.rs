//! What portable libraries expect of `clojure.core`, found by loading
//! `clojure.test.check` from source.
//!
//! Every case runs in the tree-walker and in the IR tier and must give the same
//! answer in both. This file flips the process-wide eager-lowering switch, so
//! it lives in its own test binary.

use cljrs_reader::Parser;
use cljrs_runtime::ExecutionMode;
use cljrs_runtime::env::env::Env;
use cljrs_value::Value;

fn eval_pr(mode: ExecutionMode, src: &str) -> String {
    cljrs_runtime::tiered::force_eager_lowering();
    let globals = cljrs_runtime::Runtime::builder()
        .execution_mode(mode)
        .build()
        .expect("runtime")
        .into_globals();
    let mut env = Env::new(globals, "user");
    let mut parser = Parser::new(src.to_string(), "<test>".to_string());
    let mut result = Value::Nil;
    for form in parser.parse_all().expect("parse error") {
        result = cljrs_runtime::interp::eval::eval(&form, &mut env)
            .unwrap_or_else(|e| panic!("{mode:?}: {e:?}\n{src}"));
    }
    match result {
        Value::Str(s) => s.get().as_str().to_string(),
        other => panic!("expected a string from pr-str, got a {}", other.type_name()),
    }
}

/// The last form of `src` must be a `pr-str` call.
fn assert_both_tiers(src: &str, expected: &str) {
    for mode in [ExecutionMode::TreeWalk, ExecutionMode::TieredNoJit] {
        assert_eq!(eval_pr(mode, src), expected, "{mode:?}");
    }
}

// ── JVM numeric statics and compiler flags ───────────────────────────────────

#[test]
fn integer_limits() {
    assert_both_tiers(
        "(defn f [] [Long/MAX_VALUE Long/MIN_VALUE Integer/MAX_VALUE Integer/MIN_VALUE
                     Short/MAX_VALUE Short/MIN_VALUE Byte/MAX_VALUE Byte/MIN_VALUE])
         (pr-str (f))",
        "[9223372036854775807 -9223372036854775808 2147483647 -2147483648 \
         32767 -32768 127 -128]",
    );
}

#[test]
fn long_bit_operations() {
    assert_both_tiers(
        "(defn f [] [(Long/bitCount 255) (Long/bitCount -1) (Long/reverse 1)
                     (Long/numberOfLeadingZeros 1) (Long/numberOfTrailingZeros 8)
                     (Long/numberOfLeadingZeros 0) (Long/numberOfTrailingZeros 0)])
         (pr-str (f))",
        "[8 64 -9223372036854775808 63 3 64 64]",
    );
}

#[test]
fn double_statics() {
    assert_both_tiers(
        "(defn f [] [(Math/scalb 1.5 3) (Math/scalb 1.0 -1074) (Math/getExponent 8.0)
                     (Double/isNaN Double/NaN) (Double/isInfinite 1.0)
                     (= Double/POSITIVE_INFINITY (- Double/NEGATIVE_INFINITY))
                     (= Double/MIN_VALUE (Math/scalb 1.0 -1074))
                     (> Double/MAX_VALUE 1e308)
                     (Double/longBitsToDouble (Double/doubleToLongBits 1.5))])
         (pr-str (assoc (f) 1 :min))",
        "[12.0 :min 3 true false true true true 1.5]",
    );
}

#[test]
fn compiler_flag_vars_exist() {
    assert_both_tiers(
        "(pr-str [*warn-on-reflection* *unchecked-math*
                  (binding [*unchecked-math* :warn-on-boxed] *unchecked-math*)])",
        "[false false :warn-on-boxed]",
    );
}

// ── Function names ───────────────────────────────────────────────────────────

#[test]
fn a_special_form_name_is_a_valid_fn_name() {
    assert_both_tiers(
        "(defn f [] [((fn let [x] x) 3)
                     ((fn if ([] :none) ([x] x)) 4)])
         (pr-str (f))",
        "[3 4]",
    );
}

#[test]
fn a_special_form_name_is_a_valid_macro_name() {
    assert_both_tiers(
        "(ns gen)
         (defmacro and [& forms] (vec forms))
         (in-ns 'user)
         (alias 'g 'gen)
         (pr-str [(g/and 1 2) (and 1 2)])",
        "[[1 2] 2]",
    );
}
