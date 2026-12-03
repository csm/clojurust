//! Value and collection conformance for issue #519.
//!
//! For the immutable keys exercised here, hash collections use binary `=`.
//! Long, BigInt and whole Double share exact integer equivalence. BigDecimal
//! ignores scale within its own class, and Ratio ignores unreduced spelling.
//! Finite sequences compare by contents, and metadata is transparent.
//! NaN has nonreflexive `=`. The key laws exclude NaN and keys containing it.
//! Sorted keys use `compare` equivalence, which can cross `=` classes
//! (for example Ratio and BigDecimal). The ordered fixtures use exact numeric
//! comparisons, so they make no assumptions about ties caused by promotion.

use cljrs_value::collections::array_map::THRESHOLD;
use cljrs_value::{MapValue, Value};
use proptest::prelude::*;

mod common;

// The rows describe the dialect's equivalence classes independently of the
// runtime's equality, hashing, and collection implementations.
const EQUAL_KEYS: &[[&str; 3]] = &[
    ["1", "1.0", "1N"],
    ["0", "-0.0", "0N"],
    [
        "9007199254740991",
        "9007199254740991.0",
        "9007199254740991N",
    ],
    [
        "9007199254740992",
        "9007199254740992.0",
        "9007199254740992N",
    ],
    [
        "9223372036854775808N",
        "9223372036854775808.0",
        "9.223372036854776E18",
    ],
    ["100M", "100.000M", "1E2M"],
    ["0M", "0.0M", "-0.00M"],
    ["-1.5M", "-1.50M", "-1.500M"],
    ["1/3", "2/6", "5/15"],
    ["[]", "'()", "(lazy-seq nil)"],
    ["[1 2]", "'(1N 2.0)", "(lazy-seq (list 1.0 2N))"],
    [
        "[{:nums [1M 1/2]} #{[]}]",
        "(with-meta [{:nums '(1.00M 2/4)} #{'()}] {:tag :ignored})",
        "(list {:nums (lazy-seq (list 1.0M 3/6))} (hash-set (lazy-seq nil)))",
    ],
];

const PERMUTATIONS: &str = "[[a b c] [a c b] [b a c] [b c a] [c a b] [c b a]]";

fn check(src: &str) -> Result<(), String> {
    common::eval_fresh(src)
        .map(|_| ())
        .map_err(|err| format!("{err}\n{src}"))
}

fn check_key_laws([a, b, c]: [&str; 3]) -> Result<(), String> {
    // Check symmetry and transitivity by requiring all ordered pairs to agree.
    check(&format!(
        r#"(let [[a b c] [{a} {b} {c}]
                 keys [a b c]]
             (doseq [order {PERMUTATIONS}]
               (let [items (conj order :unrelated)
                     persistent (apply hash-set items)
                     editable (reduce conj! (transient (hash-set)) items)
                     frozen (persistent! editable)]
                 (doseq [s [persistent frozen]]
                   (assert (= 2 (count s)) "set cardinality under permutation")
                   (assert (every? #(contains? s %) items) "set membership under permutation"))))
             (doseq [x keys y keys]
               (assert (= x y) "all ordered pairs in an equivalence class agree")
               (assert (= (hash x) (hash y)) "equivalent keys have equal hashes")))"#
    ))
}

fn check_map_history([a, b, c]: [&str; 3], extra: usize) -> Result<(), String> {
    let beyond_limit = THRESHOLD + extra;
    check(&format!(
        r#"(let [[a b c] [{a} {b} {c}]
                 filler (fn [i] (keyword (str "filler-" i)))
                 add-entry (fn [m i] (assoc m (filler i) i))]
             (doseq [[original replacement lookup] {PERMUTATIONS}]
               (let [small (array-map original :before)
                     at-limit (reduce add-entry small (range (dec {THRESHOLD})))
                     promoted (add-entry at-limit (dec {THRESHOLD}))
                     grown (reduce add-entry promoted (range {THRESHOLD} {beyond_limit}))
                     frozen (persistent!
                              (reduce (fn [m i] (assoc! m (filler i) i))
                                      (assoc! (transient (array-map)) lookup :before)
                                      (range {beyond_limit})))]
                 (assert (= [1 {THRESHOLD} (inc {THRESHOLD}) (inc {beyond_limit})]
                            (mapv count [small at-limit promoted grown])) "map growth")
                 (assert (and (= grown frozen) (= frozen grown))
                         "persistent and transient builds agree with equivalent keys")
                 (assert (= (hash grown) (hash frozen)) "equivalent map builds hash equally")
                 (doseq [m [small at-limit promoted grown]]
                   (assert (= :before (get m lookup)) "equivalent lookup survives growth")
                   (assert (contains? m replacement) "equivalent key survives growth")
                   (let [updated (assoc m replacement :after)
                         removed (dissoc updated lookup)
                         editable (transient m)]
                     (assert (= :before (get editable lookup)) "lookup after transient conversion")
                     (assert (= (count m) (count updated)) "assoc replaces equivalent key")
                     (assert (= :after (get updated original)) "replacement through equivalent key")
                     (assert (= (dec (count m)) (count removed)) "dissoc removes equivalent key")
                     (assert (not (contains? removed original)) "removed key is absent")
                     (assert (= updated (persistent! (assoc! editable replacement :after)))
                             "transient replacement agrees with persistent assoc")
                     (assert (= removed (persistent! (dissoc! (transient updated) lookup)))
                             "transient removal agrees with persistent dissoc")
                     (assert (= :before (get m original)) "updates preserve the input map"))))))"#
    ))
}

#[test]
fn deterministic_key_classes() {
    for &keys in EQUAL_KEYS {
        check_key_laws(keys).unwrap();
        check_map_history(keys, 3).unwrap();
    }
}

#[test]
fn persistent_map_history_crosses_the_representation_boundary() {
    let src = format!(
        "(let [m (reduce (fn [m k] (assoc m k :value)) (array-map) (range {THRESHOLD}))]
           [m (assoc m {THRESHOLD} :value) (persistent! (transient m))])"
    );
    let Value::Vector(maps) = common::eval_fresh(&src).unwrap() else {
        panic!("expected a vector of maps");
    };
    let maps: Vec<_> = maps.get().iter().collect();
    assert!(matches!(
        maps.as_slice(),
        [
            Value::Map(MapValue::Array(_)),
            Value::Map(MapValue::Hash(_)),
            Value::Map(MapValue::Hash(_)),
        ]
    ));
}

#[test]
fn distinct_keys_stay_distinct_in_both_orders() {
    for (a, b) in [
        ("nil", "[]"),
        ("nil", "(lazy-seq nil)"),
        ("[]", "(lazy-seq (list 1))"),
        ("9007199254740993", "9007199254740992.0"),
        ("9007199254740993N", "9007199254740992.0"),
        ("9223372036854775807", "9223372036854775808.0"),
        ("1", "1M"),
        ("1/2", "0.50M"),
        ("1/2", "0.5"),
    ] {
        check(&format!(
            r#"(let [a {a} b {b}]
                 (doseq [[x y] [[a b] [b a]]]
                   (assert (not (= x y)) "distinct keys compare unequal")
                   (let [s (hash-set x y) m (array-map x :x y :y)]
                     (assert (= 2 (count s) (count m)) "both keys survive insertion")
                     (assert (and (contains? s x) (contains? s y)) "both keys are members")
                     (assert (= [:x :y] [(get m x) (get m y)]) "both bindings survive"))))"#
        ))
        .unwrap();
    }
}

#[test]
fn public_equality_is_nonreflexive_for_nan() {
    check(r#"(let [nan ##NaN] (assert (not (= nan nan)) "NaN is nonreflexive"))"#).unwrap();
}

#[test]
fn vector_equality_and_comparison_keep_structural_fallbacks() {
    check(
        r#"
        (let [graph (fn [n]
                      (loop [i 5 x [n]]
                        (if (zero? i) x (recur (dec i) [x x]))))
              x (graph 1)
              y (graph 1)
              tagged (with-meta x {:tag true})]
          (assert (not (identical? x y)) "independently constructed graphs")
          (assert (and (= x y tagged) (zero? (compare x y)) (zero? (compare x tagged)))
                  "structural fallback and transparent metadata")
          (assert (and (not= x (graph 2)) (neg? (compare x (graph 2))))
                  "an early leaf difference orders distinct graphs")
          (assert (neg? (compare [0 {}] [1 {}])) "comparison stops at the first difference"))

        (let [child (with-meta [##NaN] {:tag true})
              x [child child]
              base [0]
              a (int-array [1])
              arrays [[a]]
              pending (lazy-seq (throw (ex-info "realized" {})))
              lazy-vector [[pending]]]
          (assert (and (not= x x) (zero? (compare x x))) "NaN has different equality and order")
          (assert (= base base) "cache equality for the original vector")
          (assert (zero? (compare base base)) "cache comparison for the original vector")
          (let [updated (assoc base 0 child)]
            (assert (not= updated updated) "assoc recomputes equality eligibility"))
          (assert (not= arrays arrays) "array equality is unchanged")
          (aset-int a 0 2)
          (assert (not= arrays arrays) "mutating an array does not change that policy")
          (assert (= lazy-vector lazy-vector) "same lazy child stays unrealized"))
        "#,
    )
    .unwrap();

    for (setup, kind) in [
        ("[x [[{:a 1}]]]", "map"),
        ("[x [[(int-array [1])]]]", "int-array"),
        (
            "[x [[(lazy-seq (throw (ex-info \"realized\" {})))]]]",
            "lazyseq",
        ),
        (
            "[base [0] _ (compare base base) x (assoc base 0 {})]",
            "map",
        ),
    ] {
        let src = format!("(let {setup} (compare x x))");
        let err = common::eval_fresh(&src).expect_err(&src);
        assert!(
            err.contains(&format!("cannot compare {kind} to {kind}")),
            "{err}"
        );
    }
}

#[test]
fn ordered_keys_follow_public_compare() {
    for (a, b, order) in [
        ("1", "1N", 0),
        ("1.0", "1N", 0),
        ("1/2", "0.50M", 0),
        ("-0.0", "0", 0),
        ("9007199254740992", "9007199254740993N", -1),
        ("1/2", "0.75", -1),
        ("nil", "1M", -1),
        ("(with-meta [1N] {:tag true})", "[1.0]", 0),
        ("[1]", "[1 2]", -1),
    ] {
        let reverse = -order;
        check(&format!(
            r#"(let [a {a} b {b}]
                 (doseq [[x y expected] [[a b {order}] [b a {reverse}]]]
                   (assert (= expected (compare x y)) "public comparison")
                   (let [s (sorted-set x y)
                         m (sorted-map x :first y :last)]
                     (assert (= s (conj (sorted-set x) y)) "sorted-set insertion")
                     (assert (= m (assoc (sorted-map x :first) y :last)) "sorted-map insertion")
                     (if (zero? expected)
                       (do (assert (= 1 (count s) (count m)) "compare-zero keys coalesce")
                           (assert (and (contains? s x) (contains? s y)) "both spellings find the key")
                           (assert (= :last (get m x) (get m y)) "compare-zero keys replace"))
                       (let [ordered (if (neg? expected) [x y] [y x])]
                         (assert (= ordered (vec s) (vec (keys m))) "sorted iteration order")
                         (assert (= [:first :last] [(get m x) (get m y)]) "distinct sorted bindings"))))))"#
        ))
        .unwrap();
    }
}

#[test]
fn incomparable_pairs_fail_in_public_compare_and_sorted_insertion() {
    for (a, b) in [
        ("{:a 1}", "{:b 2}"),
        ("#{1}", "#{2}"),
        ("[{:a 1}]", "[{:b 2}]"),
        ("1", ":one"),
        ("[]", "'()"),
    ] {
        for (x, y) in [(a, b), (b, a)] {
            for operation in [
                "(compare x y)",
                "(sorted-map x :first y :second)",
                "(sorted-set x y)",
                "(assoc (sorted-map x :first) y :second)",
                "(conj (sorted-set x) y)",
            ] {
                let src = format!("(let [x {x} y {y}] {operation})");
                let err = common::eval_fresh(&src).expect_err(&src);
                assert!(err.contains("cannot compare"), "{src}\n{err}");
            }
        }
    }
}

fn key_triple() -> impl Strategy<Value = [String; 3]> {
    let integer = prop_oneof![
        (-10_000i64..=10_000),
        (-32i64..=32).prop_map(|n| (1i64 << 53) + 2 * n),
    ]
    .prop_map(|n| [n.to_string(), format!("{n}N"), format!("{n}.0")]);
    let decimal = (-1000i32..=1000, 0..6u8).prop_map(|(n, scale)| {
        [
            format!("{n}E-{scale}M"),
            format!("{n}0E-{}M", scale + 1),
            format!("{n}00E-{}M", scale + 2),
        ]
    });
    let ratio = (-1000i32..=1000).prop_map(|n| {
        let p = 3 * n + 1;
        [
            format!("{p}/3"),
            format!("{}/6", 2 * p),
            format!("{}/15", 5 * p),
        ]
    });

    (prop_oneof![integer, decimal, ratio], 0..3u8).prop_map(|([a, b, c], shape)| match shape {
        0 => [a, b, c],
        1 => [
            format!("[{a}]"),
            format!("(list {b})"),
            format!("(lazy-seq (list {c}))"),
        ],
        _ => [
            format!("[{{:key [{a}]}}]"),
            format!("(with-meta [{{:key (list {b})}}] {{:tag true}})"),
            format!("(list {{:key (lazy-seq (list {c}))}})"),
        ],
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn generated_value_and_collection_laws(keys in key_triple(), extra in 0usize..6) {
        let keys = keys.each_ref().map(String::as_str);
        check_key_laws(keys).map_err(TestCaseError::fail)?;
        check_map_history(keys, extra).map_err(TestCaseError::fail)?;
    }
}
