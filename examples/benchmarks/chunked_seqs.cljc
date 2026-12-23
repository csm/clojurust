;; Chunked seq benchmarks (issue #555). Prints the mean time of 5 runs, after
;; 2 warm-up runs. Runs on cljrs, Babashka and JVM Clojure; see README.md.

(defn t [label f]
  (dotimes [_ 2] (f))
  (let [s (System/nanoTime)]
    (dotimes [_ 5] (f))
    (println label (/ (- (System/nanoTime) s) 5e6) "ms")))
(def v (vec (range 100000)))
(t "map/filter/reduce over range" #(reduce + (filter even? (map inc (range 100000)))))
(t "map over vector" #(reduce + (map inc v)))
(t "for" #(count (for [x (range 100000)] x)))
(t "doseq over vector" #(doseq [x v] x))
(t "first of seq of vector" #(dotimes [_ 100] (first (seq v))))
(t "first of small map (worst case)" #(dotimes [_ 2000] (first (map inc (range 100)))))
