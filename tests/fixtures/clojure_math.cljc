;; Every check also passes on JVM Clojure:
;;   clojure -M tests/fixtures/clojure_math.cljc
(ns clojure-math-fixture
  (:require [clojure.math :as m]))

(def inf ##Inf)
(def -inf ##-Inf)
(def max-double 1.7976931348623157E308)
(def min-double 4.9E-324)
(def max-long 9223372036854775807)
(def min-long -9223372036854775808)

(defn is=
  "Equal, with NaN equal to itself and 0.0 distinct from -0.0."
  [label expected actual]
  (when-not (= (pr-str expected) (pr-str actual))
    (throw (ex-info (str label ": expected " (pr-str expected) ", got " (pr-str actual)) {}))))

(defn near [label expected actual]
  (when-not (< (abs (- expected actual)) 1.0E-12)
    (throw (ex-info (str label ": expected about " expected ", got " actual) {}))))

(defn throws [label f]
  (when-not (= :thrown (try (f) (catch #?(:clj Throwable :default Exception) _ :thrown)))
    (throw (ex-info (str label ": expected an exception") {}))))

(defn check-transcendental []
  (is= "E" 2.718281828459045 m/E)
  (is= "PI" 3.141592653589793 m/PI)
  (near "sin" 0.8414709848078965 (m/sin 1))
  (near "cos" 0.5403023058681398 (m/cos 1))
  (near "tan" 1.5574077246549023 (m/tan 1))
  (near "asin" 1.5707963267948966 (m/asin 1))
  (near "acos" 1.0471975511965979 (m/acos 0.5))
  (near "atan" 0.7853981633974483 (m/atan 1))
  (near "atan2" 2.356194490192345 (m/atan2 1 -1))
  (near "sinh" 1.1752011936438014 (m/sinh 1))
  (near "cosh" 1.543080634815244 (m/cosh 1))
  (near "tanh" 0.7615941559557649 (m/tanh 1))
  (is= "to-radians" 3.141592653589793 (m/to-radians 180))
  (is= "to-degrees" 180.0 (m/to-degrees m/PI))
  (near "exp" m/E (m/exp 1))
  (near "expm1" 1.7182818284590453 (m/expm1 1))
  (near "log" 1.0 (m/log m/E))
  (near "log10" 3.0 (m/log10 1000))
  (near "log1p" 0.6931471805599453 (m/log1p 1))
  (is= "log of a negative" ##NaN (m/log -1))
  (is= "sqrt" 3.0 (m/sqrt 9))
  (is= "cbrt" -3.0 (m/cbrt -27))
  (is= "hypot" 5.0 (m/hypot 3 4))
  (is= "ratio argument" 0.5 (m/sqrt 1/4)))

(defn check-pow []
  (is= "pow" 1024.0 (m/pow 2 10))
  (is= "pow NaN 0" 1.0 (m/pow ##NaN 0))
  (is= "pow 1 NaN" ##NaN (m/pow 1 ##NaN))
  (is= "pow 1 inf" ##NaN (m/pow 1 inf))
  (is= "pow -1 -inf" ##NaN (m/pow -1 -inf)))

(defn check-rounding []
  (is= "ceil" -1.0 (m/ceil -1.5))
  (is= "floor" -2.0 (m/floor -1.5))
  (is= "rint" [2.0 4.0 -2.0] (mapv m/rint [2.5 3.5 -2.5]))
  (is= "round" [3 -2 2 0 0] (mapv m/round [2.5 -2.5 2.4 0.49999999999999994 ##NaN]))
  (is= "round saturates" [max-long min-long] (mapv m/round [inf -inf]))
  (is= "signum" [1.0 -1.0 0.0 -0.0 ##NaN] (mapv m/signum [5 -5 0.0 -0.0 ##NaN]))
  (is= "copy-sign" -3.0 (m/copy-sign 3 -0.0)))

(defn check-ieee []
  (is= "IEEE-remainder" [-1.0 1.0 -1.0 2.0 -2.0]
       [(m/IEEE-remainder 5 3) (m/IEEE-remainder -5 3) (m/IEEE-remainder 5 -3)
        (m/IEEE-remainder 10 4) (m/IEEE-remainder 6 4)])
  (is= "IEEE-remainder zero" [0.0 -0.0 ##NaN ##NaN]
       [(m/IEEE-remainder 6 3) (m/IEEE-remainder -6 3)
        (m/IEEE-remainder 1 0) (m/IEEE-remainder inf 1)])
  (is= "IEEE-remainder extremes" [3.0 0.0 min-double (- (* 0.75 max-double) max-double)]
       [(m/IEEE-remainder 3 inf) (m/IEEE-remainder max-double min-double)
        (m/IEEE-remainder (* 4 min-double) (* 3 min-double))
        (m/IEEE-remainder (* 0.75 max-double) max-double)])
  (is= "ulp" [2.220446049250313E-16 min-double 1.9958403095347198E292 inf ##NaN]
       (mapv m/ulp [1 0 max-double -inf ##NaN]))
  (is= "next-up" [1.0000000000000002 min-double inf] (mapv m/next-up [1 0 max-double]))
  (is= "next-down" [0.9999999999999999 (- min-double) max-double] (mapv m/next-down [1 0 inf]))
  (is= "next-after" [1.0000000000000002 0.9999999999999999 -0.0 ##NaN]
       [(m/next-after 1 2) (m/next-after 1 0) (m/next-after 0.0 -0.0) (m/next-after 1 ##NaN)])
  (is= "get-exponent" [0 3 -1 -1023 -1023 1024 1024]
       (mapv m/get-exponent [1 8 0.5 0 min-double inf ##NaN]))
  (is= "scalb" [8.0 0.25 inf 0.0 min-double max-double]
       [(m/scalb 1 3) (m/scalb 1 -2) (m/scalb 1 5000) (m/scalb 1 -5000)
        (m/scalb 1 -1074) (m/scalb (m/scalb max-double -900) 900)])
  (is= "scalb across the range" [1.0 1.0]
       [(m/scalb min-double 1074) (m/scalb (m/scalb 1 1023) -1023)])
  ;; The smallest double times 1 + 2^-52, and times 1.5 (a tie, to even).
  (is= "scalb into the subnormals" [min-double (* 2 min-double)]
       [(m/scalb 1.0000000000000002 -1074) (m/scalb 1.5 -1074)]))

(defn check-longs []
  (is= "exact" [5 -1 6 2 0 -1]
       [(m/add-exact 2 3) (m/subtract-exact 2 3) (m/multiply-exact 2 3)
        (m/increment-exact 1) (m/decrement-exact 1) (m/negate-exact 1)])
  (throws "add-exact" #(m/add-exact max-long 1))
  (throws "subtract-exact" #(m/subtract-exact min-long 1))
  (throws "multiply-exact" #(m/multiply-exact max-long 2))
  (throws "increment-exact" #(m/increment-exact max-long))
  (throws "decrement-exact" #(m/decrement-exact min-long))
  (throws "negate-exact" #(m/negate-exact min-long))
  (is= "floor-div" [-4 -4 3 -3 min-long]
       [(m/floor-div -7 2) (m/floor-div 7 -2) (m/floor-div -7 -2)
        (m/floor-div -6 2) (m/floor-div min-long -1)])
  (is= "floor-mod" [1 -1 -1 0 0]
       [(m/floor-mod -7 2) (m/floor-mod 7 -2) (m/floor-mod -7 -2)
        (m/floor-mod -6 2) (m/floor-mod min-long -1)])
  (throws "floor-div by zero" #(m/floor-div 1 0))
  (throws "floor-mod by zero" #(m/floor-mod 1 0)))

(defn check-double-to-long []
  ;; 2^63 as a double counts as the greatest long.
  (is= "in range" [1 -1 max-long min-long 0]
       (mapv #(m/add-exact % 0)
             [1.5 -1.5 9.223372036854775807E18 -9.223372036854775808E18 ##NaN]))
  (doseq [x [1.0E300 -1.0E300 9.223372036854777856E18 inf -inf]]
    (throws "add-exact out of range" #(m/add-exact x 0))
    (throws "negate-exact out of range" #(m/negate-exact x))
    (throws "floor-div out of range" #(m/floor-div x 2))
    (throws "floor-mod out of range" #(m/floor-mod 2 x))
    (throws "scalb out of range" #(m/scalb 1 x)))
  (throws "scalb out of the int range" #(m/scalb 1 3000000000)))

(defn check-arguments []
  (throws "nil" #(m/sqrt nil))
  (throws "string" #(m/sqrt "4"))
  (throws "string long" #(m/add-exact "1" 2))
  (is= "random" true (every? #(and (<= 0.0 %) (< % 1.0)) (repeatedly 20 m/random))))

(dotimes [_ 50]
  (check-transcendental)
  (check-pow)
  (check-rounding)
  (check-ieee)
  (check-longs)
  (check-double-to-long)
  (check-arguments))
(println "done")
