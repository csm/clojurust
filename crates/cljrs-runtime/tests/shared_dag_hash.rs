//! Runtime coverage for hashing shared immutable collection graphs (issue #531).

mod common;

#[test]
fn shared_dags_work_as_hashed_keys_and_memoized_arguments() {
    // Keep the depth bounded: equality on a shared graph can still traverse its
    // unfolded structure. Each level shares the previous value twice.
    let src = r#"
      (let [dag (fn [step depth]
                  (loop [x :leaf n depth]
                    (if (zero? n) x (recur (step x) (dec n)))))
            shapes [(fn [x] [x x])
                    (fn [x] (list x x))
                    (fn [x] {:left x :right x})
                    (fn [x] #{x [:branch x]})]
            ;; Pass the array-map threshold to exercise the HAMT's key hashes.
            fillers (range 16)
            seed (zipmap fillers fillers)
            calls (atom 0)]
        (doseq [shape shapes]
          (let [x (dag shape 9)
                first-hash (hash x)
                m (assoc seed x :found)
                s (hash-set x)
                cached (memoize (fn [x] (swap! calls inc) :computed))]
            (assert (= first-hash (hash x) (hash x)) "repeat hashing")
            (assert (= :found (get m x)) "map lookup")
            (assert (contains? s x) "set membership")
            (doseq [k fillers] (cached k))
            (let [before @calls]
              (assert (= :computed (cached x) (cached x)) "memoized result")
              (assert (= (inc before) @calls) "second invocation hits cache"))))
        ;; Controls cover a single-child graph and a small flat collection.
        (doseq [x [(dag vector 9) [1 2 3 :a :b]]]
          (assert (= (hash x) (hash x)) "control hash")
          (assert (= :found (get (assoc seed x :found) x)) "control lookup")))"#;
    common::eval_fresh(src).unwrap();
}

#[test]
fn shared_and_unshared_sequence_representations_obey_hash_laws() {
    let src = r#"
      (let [shared [1 2]
            vector-value [shared shared]
            list-value (list (list 1N 2.0) (list 1N 2.0))
            fillers (range 16)
            m (assoc (zipmap fillers fillers) vector-value :found)]
        (assert (= vector-value list-value) "sequential values compare equal")
        (assert (= (hash vector-value) (hash list-value)) "equal values hash equally")
        (assert (= :found (get m list-value))
                "equivalent representation finds map key")
        (assert (contains? (hash-set vector-value) list-value)
                "equivalent representation finds set member"))"#;
    common::eval_fresh(src).unwrap();
}

#[test]
fn fibonacci_graph_evaluation_reuses_memoized_nodes() {
    // This visits enough keys to grow the memo table into a hash map.
    let src = r#"
      (defn fibonacci-circuit [n]
        (loop [i 1 a [:const 0] b [:const 1]]
          (if (= i n) b (recur (inc i) b [:add b a]))))

      (def body-calls (atom 0))
      (def evaluate
        (memoize
          (fn [e]
            (swap! body-calls inc)
            (if (= :const (first e))
              (second e)
              (+ (evaluate (second e)) (evaluate (nth e 2)))))))

      (let [expression (fibonacci-circuit 15)]
        (assert (= 610 (evaluate expression)) "Fibonacci result")
        (assert (= 16 @body-calls) "each distinct node is evaluated once")
        (assert (= 610 (evaluate expression)) "cached Fibonacci result")
        (assert (= 16 @body-calls) "root lookup hits the cache"))"#;
    common::eval_fresh(src).unwrap();
}

#[test]
fn distinct_coalesces_requests_with_a_shared_expression() {
    let src = r#"
      (let [expression (loop [i 9 e [:const 2]]
                         (if (zero? i) e (recur (dec i) [:mul e e])))
            request {:kind :compile :expression expression :job-id [:doc-17 42 :native]}
            requests (repeat 8 request)]
        (assert (= 1 (count (distinct requests))) "one distinct compilation request"))"#;
    common::eval_fresh(src).unwrap();
}

#[test]
fn shared_mutable_children_are_rehashed_after_lazy_realization() {
    let src = r#"
      (let [a (int-array [1])
            child [(with-meta [a] {:tag :ignored})]
            mutate (lazy-seq (aset-int a 0 2) nil)
            graph [child mutate child]
            before [[(int-array [1])]]
            after [[(int-array [2])]]]
        (assert (= (hash graph) (hash [before [] after])) "reads straddle realization")
        (assert (= (hash graph) (hash [after [] after])) "fresh hash sees the update"))"#;
    common::eval_fresh(src).unwrap();
}
