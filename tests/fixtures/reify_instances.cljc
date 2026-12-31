(ns reify-instances)

(defprotocol Shape
  (area [this] [this scale])
  (label [this opts]))

(defprotocol Other
  (other [this]))

(defn shape [n]
  (reify Shape
    (area [_] n)
    (area [_ scale] (* n scale))
    (label [_ {:keys [n]}] n)
    Other
    (other [_] [:other n])))

(def one (shape 1))
(def two (shape 2))

;; Each instance keeps the locals of the evaluation that made it.
(assert (= [1 2] [(area one) (area two)]))
(assert (= [10 20] [(area one 10) (area two 10)]))
(assert (= [[:other 1] [:other 2]] [(other one) (other two)]))

(def shapes (mapv shape (range 200)))

;; The instances stay correct at one hot call site, and after a collection.
(defn total [xs]
  (reduce (fn [acc x] (+ acc (area x) (area x 2))) 0 xs))

(dotimes [_ 50]
  (assert (= (* 3 (reduce + (range 200))) (total shapes))))
(dotimes [i 20000]
  (vec (range 10)))
(assert (= (* 3 (reduce + (range 200))) (total shapes)))

;; A param shadows a captured local, also when it is destructured.
(assert (= :param (label one {:n :param})))
(assert (nil? (label one {})))

;; A captured local is not a field.
(assert (nil? (:n one)))
(assert (nil? (get one :n)))

;; An instance equals only itself.
(assert (= one one))
(assert (not= (shape 1) (shape 1)))
(assert (= 2 (count (set [one one (shape 1)]))))
(assert (= :found (get {one :found} one)))

;; An instance is not associative.
(defn fails? [f]
  (try
    (f)
    false
    (catch #?(:clj Throwable :default Exception) _ true)))

(dotimes [_ 50]
  (assert (fails? #(assoc one :a 1)))
  (assert (fails? #(assoc one :a 1 :b 2)))
  (assert (fails? #(assoc (with-meta one {:k :v}) :a 1)))
  (assert (fails? #(assoc-in one [:a] 1)))
  (assert (fails? #(assoc-in {:one one} [:one :a] 1)))
  (assert (fails? #(update one :a identity))))

;; A method that calls its own name dispatches again.
(defn wrap [inner]
  (reify Shape
    (area [_] (inc (area inner)))))

(assert (= 4 (area (wrap (wrap two)))))

;; An instance made inside a method closes over that call.
(defprotocol Counter
  (step [this]))

(defn counter [n]
  (reify Counter
    (step [_] [n (counter (inc n))])))

(let [[a next-a] (step (counter 0))
      [b next-b] (step (counter 10))
      [c _] (step next-a)
      [d _] (step next-b)]
  (assert (= [0 10 1 11] [a b c d])))

(assert (satisfies? Shape one))
(assert (satisfies? Other one))
(assert (not (satisfies? Counter one)))

;; The type of the form extends the protocols, but is not an extender.
(assert (extends? Shape (type one)))
(assert (extends? Other (type one)))
(assert (not (extends? Counter (type one))))
(assert (nil? (extenders Shape)))

;; Metadata does not hide the methods.
(def annotated (with-meta one {:k :v}))
(assert (= {:k :v} (meta annotated)))
(assert (= 1 (area annotated)))

;; An impl for every type answers only for an instance that does not implement
;; the protocol itself.
(defprotocol Partial
  (present [this])
  (absent [this]))

(extend-protocol Partial
  #?(:clj Object :default Object)
  (present [_] :object)
  (absent [_] :object))

(def part (reify Partial (present [_] :instance)))

(defn absent-fails? [x]
  (try
    (absent x)
    false
    (catch #?(:clj Throwable :default Exception) _ true)))

(dotimes [_ 50]
  (assert (= :instance (present part)))
  (assert (= :object (present one)))
  (assert (= :object (absent one)))
  (assert (absent-fails? part)))

(println "done")
