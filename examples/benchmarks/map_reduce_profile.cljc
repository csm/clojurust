;; A long-running map and reduce loop, for profiling and for measuring memory
;; use. See README.md.

(def v (vec (range 100000)))
(dotimes [_ 150] (reduce + (map inc v)))
