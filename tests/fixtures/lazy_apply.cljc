;; Issue #557: `apply` must not realize more of its final argument than it
;; needs to choose an arity.  Run by `crates/cljrs/tests/lazy_apply.rs` in every
;; execution tier and by `aot_lazy_apply` in the AOT tests.  Prints one line per
;; failing check, then `done`.
;;
;; Realization counts: an arity that needs `n` required arguments realizes at
;; most `n + 1` elements (prefix arguments included).

(def failures (atom #{}))
(def seen (atom 0))

(defn check [label expected actual]
  (when-not (= expected actual)
    (swap! failures conj [label :expected expected :got actual])))

(defn src [i]
  (lazy-seq
    (swap! seen inc)
    (cons i (src (inc i)))))

(defn boom [] (lazy-seq (throw (ex-info "tail was realized" {}))))

(defn counted [thunk]
  (reset! seen 0)
  (let [r (thunk)]
    [r @seen]))

(defn attempt [thunk]
  (try (thunk) (catch Exception _ :error)))

;; ── variadic Clojure callees ──

(defn rest0 [& r] :x)
(defn rest1 [a & r] a)
(defn rest2 [a b & r] [a b])
(defn rest3 [a b c & r] [a b c])
(defn all [& xs] xs)
(defn head [& xs] (first xs))
(defn tail-of [a & r] r)

(defn infinite-checks []
  (check :first 0 (apply head (src 0)))
  (check :range 0 (apply (fn [& xs] (first xs)) (range)))
  (check :rest0 [:x 1] (counted #(apply rest0 (src 0))))
  (check :rest1 [0 2] (counted #(apply rest1 (src 0))))
  (check :rest2 [[0 1] 3] (counted #(apply rest2 (src 0))))
  (check :rest2-prefix2 [[8 9] 1] (counted #(apply rest2 8 9 (src 0))))
  (check :rest1-prefix2 [8 0] (counted #(apply rest1 8 9 (src 0))))
  (check :rest0-prefix2 [:x 0] (counted #(apply rest0 8 9 (src 0))))
  (check :rest3-prefix1 [[8 0 1] 3] (counted #(apply rest3 8 (src 0))))
  (check :rest-values [1 2 3] (vec (take 3 (apply tail-of 0 (src 1)))))
  (check :rest-prefix-values [2 3 4 5] (vec (take 4 (apply tail-of 1 2 3 (src 4))))))

(defn throwing-tail-checks []
  (check :throw-rest1 1 (apply rest1 1 2 (boom)))
  (check :throw-rest0 :x (apply rest0 1 (boom)))
  (check :throw-rest2 [1 2] (apply rest2 1 2 3 (boom)))
  ;; The tail decides whether the rest is nil, so it must be realized here.
  (check :throw-needed :error (attempt #(apply rest1 1 (boom))))
  (check :throw-later 1 (first (apply all 1 (boom)))))

(defn identity-checks []
  (let [s (seq (src 0))]
    (check :same-seq true (identical? s (apply all s))))
  (check :nil-rest nil (apply tail-of [1]))
  (check :nil-rest-lazy nil (apply tail-of (take 1 (src 0))))
  (check :nil-rest-direct nil (tail-of 1))
  (check :nil-tail [1 2] (apply all 1 2 nil))
  (check :nil-only nil (apply all nil))
  (check :empty-vector nil (apply all []))
  (check :map-tail [[:a 1]] (apply all {:a 1}))
  (check :string-tail [\a \b] (apply all "ab"))
  (check :set-tail [1] (apply all #{1}))
  (check :array-tail [1 2] (apply all (into-array [1 2])))
  (check :array-tail-prefix [0 1 2] (apply all 0 (into-array [1 2])))
  (check :vector-rest false (vector? (apply all [1 2])))
  (check :vector-prefix [1 2 3] (apply all 1 [2 3]))
  (check :prefix-count 5 (count (apply all 1 2 3 [4 5]))))

;; ── multiple arities ──

(defn multi
  ([a] [1 a])
  ([a b c] [3 a b c])
  ([a b c d & r] [:v a b c d]))

(defn low
  ([a] [1 a])
  ([a b & r] [:v a b]))

(defn fixed
  ([a] [1 a])
  ([a b c] [3 a b c]))

(defn one [a] a)

(defn multi-checks []
  (check :multi-inf [[:v 0 1 2 3] 5] (counted #(apply multi (src 0))))
  (check :multi-1 [1 0] (apply multi (take 1 (src 0))))
  (check :multi-3 [3 0 1 2] (apply multi (take 3 (src 0))))
  (check :multi-4 [:v 0 1 2 3] (apply multi (take 4 (src 0))))
  (check :multi-none :error (attempt #(apply multi (take 2 (src 0)))))
  (check :low-inf [[:v 0 1] 3] (counted #(apply low (src 0))))
  (check :low-1 [1 0] (apply low (take 1 (src 0))))
  (check :fixed-inf [:error 4] (counted #(attempt (fn [] (apply fixed (src 0))))))
  (check :fixed-3 [3 0 1 2] (apply fixed (take 3 (src 0))))
  (check :one-inf [:error 2] (counted #(attempt (fn [] (apply one (src 0))))))
  (check :one-ok 5 (apply one [5]))
  (check :one-too-many :error (attempt #(apply one [1 2]))))

;; ── destructuring rest params ──

(defn destr [& [a b]] [a b])
(defn destr-rest [x & [a & more]] [x a (first more)])
(defn kw [a & {:keys [x]}] [a x])

(defn destructuring-checks []
  (check :destr [[0 1] 2] (counted #(apply destr (src 0))))
  (check :destr-rest [0 1 2] (apply destr-rest (src 0)))
  (check :destr-short [1 nil] (apply destr [1]))
  (check :destr-none [nil nil] (apply destr []))
  (check :let-destr [0 1] (let [[a b] (src 0)] [a b]))
  (check :let-destr-rest [0 1] (let [[a & r] (src 0)] [a (first r)]))
  (check :kw [1 5] (apply kw 1 [:x 5]))
  (check :kw-map [1 5] (apply kw 1 [{:x 5}]))
  (check :kw-direct [1 5] (kw 1 :x 5))
  (check :kw-none [1 nil] (apply kw [1])))

;; ── closures (compiled closures pack their own rest argument) ──

(defn mk-variadic [k] (fn [& xs] [k (first xs)]))
(defn mk-tail [k] (fn [a & r] r))
(defn mk-multi [k] (fn ([a] [k a]) ([a b & r] [k a b])))
(defn mk-fixed [k] (fn ([a] [k a]) ([a b] [k a b])))

(defn closure-checks []
  (check :clo-variadic [[:k 0] 1] (counted #(apply (mk-variadic :k) (src 0))))
  (check :clo-nil-rest nil ((mk-tail :k) 1))
  (check :clo-nil-rest-apply nil (apply (mk-tail :k) [1]))
  (check :clo-multi [[:k 0 1] 3] (counted #(apply (mk-multi :k) (src 0))))
  (check :clo-multi-1 [:k 7] (apply (mk-multi :k) [7]))
  (check :clo-fixed [:error 3] (counted #(attempt (fn [] (apply (mk-fixed :k) (src 0))))))
  (check :clo-fixed-ok [:k 1 2] (apply (mk-fixed :k) [1 2])))

;; ── other callees ──

(defmulti by-head (fn [a & _] a))
(defmethod by-head 0 [a & r] [:zero a (first r)])
(defmethod by-head :default [& r] :other)

(defprotocol Pm (pm [this]) (pm2 [this a]))
(extend-type Long Pm (pm [this] 1) (pm2 [this a] 2))

(defrecord Rec [a])

(defn other-callee-checks []
  (check :partial 1 (apply (partial rest1 1) (src 0)))
  (check :partial-none 0 (apply (partial head) (src 0)))
  (check :comp 0 (apply (comp identity head) (src 0)))
  (check :complement false (apply (complement rest0) (src 0)))
  (check :juxt [0 :x] (apply (juxt head rest0) (src 0)))
  (check :var 0 (apply #'head (src 0)))
  (check :multifn [:zero 0 1] (apply by-head (src 0)))
  (check :multifn-finite :other (apply by-head [5]))
  (check :protocol-1 1 (apply pm [1]))
  (check :protocol-2 2 (apply pm2 1 (take 1 (src 0))))
  (check :protocol-inf :error (attempt #(apply pm (src 0))))
  (check :kw-callee 1 (apply :a [{:a 1}]))
  (check :kw-inf :error (attempt #(apply :a (src 0))))
  (check :map-callee 1 (apply {:a 1} [:a]))
  (check :map-inf :error (attempt #(apply {:a 1} (src 0))))
  (check :set-inf :error (attempt #(apply #{1} (src 0))))
  (check :vector-inf :error (attempt #(apply [1] (src 0))))
  (check :number-inf :error (attempt #(apply 1 (src 0))))
  (check :native-fixed-inf :error (attempt #(apply inc (src 0))))
  (check :native-str "ab" (apply str "ab"))
  (check :native-plus 6 (apply + [1 2 3]))
  (check :native-max 4 (apply max (take 5 (src 0))))
  ;; Protocol dispatch and `concat` must not look past what they are given.
  (check :protocol-throw :error (attempt #(apply pm2 1 2 (boom))))
  (check :protocol-prefix-unread 1 (second (counted #(attempt (fn [] (apply pm2 1 2 (src 0)))))))
  (check :meta-tail 0 (apply head (with-meta (src 0) {:k 1})))
  (check :record-tail [[:a 1]] (apply all (->Rec 1)))
  (check :swap [1 2] (apply swap! (atom [1]) conj [2])))

(defn lazy-producer-checks []
  (check :concat [0 0 1] (vec (take 3 (apply concat (map (fn [i] [i i]) (src 0))))))
  (check :concat-prefix [:a 0 1] (vec (take 3 (apply concat [:a] (map vector (src 0))))))
  (check :concat-finite [1 2 3] (vec (apply concat [[1] (list 2) [3]])))
  (check :map-n [[1 3] [2 4]] (vec (apply map vector [[1 2] [3 4]])))
  (check :map-lazy [1 2 3] (vec (take 3 (apply map inc [(src 0)]))))
  (check :mapcat [0 1 2] (vec (take 3 (mapcat vector (src 0))))))

(defn comparison-checks []
  (check :eq-inf false (apply = (src 0)))
  (check :eq-realized [false 2] (counted #(apply = (src 0))))
  (check :not=-inf true (apply not= (src 0)))
  (check :gt-inf false (apply > (src 0)))
  (check :lt-inf false (apply < 1 (src 0)))
  (check :eq-finite true (apply = (take 3 (repeat 1))))
  (check :lt-finite true (apply < 0 (take 3 (src 1))))
  (check :eq-one true (apply = (take 1 (src 0))))
  (check :eq-none :error (attempt #(apply = (take 0 (src 0))))))

(defn first-class-checks []
  (check :apply-apply 0 (apply apply head [(src 0)]))
  (check :apply-apply-prefix 1 (apply apply [rest1 1 (src 0)]))
  (check :map-apply [0] (vec (map apply [head] [(src 0)])))
  (check :partial-apply 0 ((partial apply head) (src 0)))
  (check :held-apply 0 (let [f apply] (f head (src 0))))
  (check :reduce-apply 1 (reduce apply rest1 [[1 (src 0)]])))

(defn count-down [n & xs]
  (if (< n 3)
    (recur (inc n) (rest xs))
    (first xs)))

(defn recur-checks []
  (check :recur-inf 3 (apply count-down 0 (src 0)))
  (check :recur-finite 4 (count-down 0 1 2 3 4)))

(defn run-checks []
  (infinite-checks)
  (throwing-tail-checks)
  (identity-checks)
  (multi-checks)
  (destructuring-checks)
  (closure-checks)
  (other-callee-checks)
  (lazy-producer-checks)
  (comparison-checks)
  (first-class-checks)
  (recur-checks))

(dotimes [_ 30] (run-checks))

(doseq [f @failures] (println "FAIL" f))
(println "done")
