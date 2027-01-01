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
fn double_to_long_bits_has_one_nan() {
    assert_both_tiers(
        "(defn f [] (mapv (fn [bits] (Double/doubleToLongBits (Double/longBitsToDouble bits)))
                          [-2251799813685248 9221120237041090561 -9223372036854775808]))
         (pr-str (f))",
        "[9221120237041090560 9221120237041090560 -9223372036854775808]",
    );
}

#[test]
fn scalb_rounds_once() {
    // The first result is just above half of `Double/MIN_VALUE`, the second is
    // exactly half and rounds to even.
    assert_both_tiers(
        "(defn f []
           (let [x (Math/scalb (+ 1.0 (Math/scalb 1.0 -52)) -61)]
             [(= Double/MIN_VALUE (Math/scalb x -1014))
              (Math/scalb (Math/scalb 1.0 -61) -1014)
              (= Double/MIN_VALUE (Math/scalb 1.0 -1074))
              (= 1.0 (Math/scalb Double/MIN_VALUE 1074))
              (= Double/MAX_VALUE (Math/scalb (Math/scalb Double/MAX_VALUE -2000) 2000))
              (= 8.0 (Math/scalb (Math/scalb 1.0 -1000) 1003))
              (Double/isInfinite (Math/scalb 1.0 1024))
              (Math/scalb Double/MAX_VALUE Long/MIN_VALUE)
              (Double/isInfinite (Math/scalb Double/MIN_VALUE Long/MAX_VALUE))]))
         (pr-str (f))",
        "[true 0.0 true true true true true 0.0 true]",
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

// ── A namespace with its own `let` ───────────────────────────────────────────

const EXCLUDES_LET: &str = "(ns gen (:refer-clojure :exclude [let])
                                     (:require [clojure.core :as core]))";

#[test]
fn a_core_alias_names_a_special_form() {
    assert_both_tiers(
        &format!(
            "{EXCLUDES_LET}
             (core/defn f [coll]
               (core/let [v (vec coll)]
                 (clojure.core/loop [i 0 acc 0]
                   (core/if (core/and (< i (count v)) true)
                     (recur (inc i) (+ acc (nth v i)))
                     acc))))
             (pr-str (mapv f (repeat 3 [1 2 3])))"
        ),
        "[6 6 6]",
    );
}

#[test]
fn closures_see_locals_bound_through_a_core_alias() {
    assert_both_tiers(
        &format!(
            "{EXCLUDES_LET}
             (defn adder [x]
               (core/let [y (* 2 x)]
                 (core/fn [z] (core/let [x 100 w y] (+ x w z)))))
             (pr-str (mapv (fn [f] (f 1)) [(adder 1) (adder 2)]))"
        ),
        "[103 105]",
    );
}

#[test]
fn a_core_alias_inside_a_reader_conditional() {
    // `clojure.test.check.generators/rand-range` has this shape.
    assert_both_tiers(
        &format!(
            "{EXCLUDES_LET}
             (defn f [x]
               (core/let [a x]
                 #?(:clj 0 :cljrs (core/let [w (inc a)] (if (< w 3) w (- w))))))
             (defn g ([x] #?(:cljrs (when-let [w x] (inc w))))
                     ([x y] [#?@(:cljrs [(core/let [w x] w) (when-let [v y] v)])]))
             (pr-str [(mapv f [1 2 3]) (g 1) (g 1 2)])"
        ),
        "[[2 -3 -4] 2 [1 2]]",
    );
}

#[test]
fn a_macro_named_like_a_special_form_does_not_capture_the_core_one() {
    // `clojure.test.check.generators` defines `let` after using `core/let`,
    // and core macros expand into a bare `let`.
    assert_both_tiers(
        &format!(
            "{EXCLUDES_LET}
             (defmacro let [bindings & body] :own)
             (defn f [x] (core/let [w x] (inc w)))
             (defn g [x] (when-let [w x] (inc w)))
             (defn h [x] (if-let [w x] (cond-> w true inc) 0))
             (in-ns 'user)
             (alias 'g 'gen)
             (defn i [x] (g/let [w x] w))
             (pr-str [(gen/f 1) (gen/g 1) (gen/h 1) (i 1)])"
        ),
        "[2 2 2 :own]",
    );
}

#[test]
fn syntax_quote_names_the_macro_of_the_namespace() {
    // `clojure.test.check.generators/let` recurs through its own template.
    // `def` stays bare: it is a special symbol on the JVM too.
    assert_both_tiers(
        &format!(
            "{EXCLUDES_LET}
             (defmacro let [bindings & body]
               (if (empty? bindings)
                 `(do ~@body)
                 (core/let [[name value & more] bindings]
                   `((fn [~name] (let [~@more] ~@body)) [:own ~value]))))
             (defmacro def [name] name)
             (defn template [] `(def let fn))
             (in-ns 'user)
             (alias 'g 'gen)
             (defn f [x] (g/let [a x b a] [a b]))
             (pr-str [(f 1) (gen/template) `let])"
        ),
        "[[[:own 1] [:own [:own 1]]] (def gen/let clojure.core/fn) clojure.core/let]",
    );
}

#[test]
fn an_alias_of_another_namespace_is_an_ordinary_call() {
    assert_both_tiers(
        "(ns gen (:refer-clojure :exclude [let]))
         (defmacro let [bindings body] `[:gen ~(count bindings) ~body])
         (in-ns 'user)
         (alias 'g 'gen)
         (defn f [] (g/let [a 1] 2))
         (pr-str (f))",
        "[:gen 2 2]",
    );
}

// ── Destructuring and count ──────────────────────────────────────────────────

#[test]
fn map_destructuring_reads_a_record() {
    assert_both_tiers(
        "(defrecord Point [x y])
         (defn f [{:keys [x z] :or {z 3} b :y :as p}] [x b z (:x p)])
         (pr-str (mapv f [(->Point 1 2) (assoc (->Point 4 5) :z 6)]))",
        "[[1 2 3 1] [4 5 6 4]]",
    );
}

#[test]
fn map_destructuring_asks_get() {
    assert_both_tiers(
        "(defn f [{a 0 b :k}] [a b])
         (pr-str (mapv f [[10 20] \"xy\" #{0 :k} nil 7]))",
        "[[10 nil] [\\x nil] [0 :k] [nil nil] [nil nil]]",
    );
}

#[test]
fn sequential_destructuring_of_strings_and_arrays() {
    assert_both_tiers(
        "(defn f [[a & more]] [a more])
         (pr-str (mapv f [\"xyz\" (object-array [1 nil 3]) (long-array [1 2])
                          (int-array [1 2]) (double-array [1.5]) (object-array 0)]))",
        "[[\\x (\\y \\z)] [1 (nil 3)] [1 (2)] [1 (2)] [1.5 nil] [nil nil]]",
    );
}

#[test]
fn count_of_an_array() {
    assert_both_tiers(
        "(defn f [a] (count a))
         (pr-str (mapv f [(object-array 3) (long-array 2) (int-array 0) (byte-array 4)
                          (char-array 5) (boolean-array 6) (double-array 7)]))",
        "[3 2 0 4 5 6 7]",
    );
}
