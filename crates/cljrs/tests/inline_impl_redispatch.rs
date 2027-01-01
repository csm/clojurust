//! A method body that calls its own method name dispatches through the
//! protocol, in every tier (issue #278).
use std::process::Command;

#[test]
fn a_method_body_redispatches_its_own_name() {
    let program = r#"
(defprotocol Show (show [x]) (show-with [x suffix]))

(defrecord Leaf []
  Show
  (show [_] "leaf")
  (show-with [_ suffix] (str "leaf" suffix)))

(defrecord Rec [inner]
  Show
  (show [_] (if inner (str "rec->" (show inner)) "WRONG"))
  (show-with [_ suffix] (str "rec->" (show-with inner suffix))))

(deftype Typ [inner]
  Show
  (show [_] (if inner (str "typ->" (show inner)) "WRONG"))
  (show-with [_ suffix] (str "typ->" (show-with inner suffix))))

(defn reified [inner]
  (reify Show
    (show [_] (str "reify->" (show inner)))
    (show-with [_ suffix] (str "reify->" (show-with inner suffix)))))

;; `recur` in a method still targets the method itself.
(defprotocol Count (count-down [this n]))
(defrecord Counter []
  Count
  (count-down [this n] (if (pos? n) (recur this (dec n)) :done)))

(defn check []
  (assert (= "rec->leaf" (show (->Rec (->Leaf)))))
  (assert (= "typ->leaf" (show (->Typ (->Leaf)))))
  (assert (= "reify->leaf" (show (reified (->Leaf)))))
  (assert (= "rec->rec->leaf" (show (->Rec (->Rec (->Leaf))))))
  (assert (= "rec->typ->leaf" (show (->Rec (->Typ (->Leaf))))))
  (assert (= "rec->leaf!" (show-with (->Rec (->Leaf)) "!")))
  (assert (= "typ->leaf!" (show-with (->Typ (->Leaf)) "!")))
  (assert (= "reify->leaf!" (show-with (reified (->Leaf)) "!")))
  (assert (= :done (count-down (->Counter) 50))))

(dotimes [_ 500] (check))
(println :ok)
"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("redispatch.cljc");
    std::fs::write(&path, program).unwrap();
    for (jit, ir) in [("0", "0"), ("0", "1"), ("2", "1")] {
        let result = Command::new(env!("CARGO_BIN_EXE_cljrs"))
            .args(["--no-config", "--jit-threshold", jit, "--ir-threshold", ir])
            .arg("run")
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "jit={jit} ir={ir}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), ":ok");
    }
}
