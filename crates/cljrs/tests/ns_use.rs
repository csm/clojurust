//! `(ns … (:use …))` and `use` refer another namespace's publics (issue #557).
use std::path::Path;
use std::process::{Command, Output};

const TIERS: [(&str, &str); 3] = [("0", "0"), ("0", "1"), ("2", "1")];

const LIB: &str = r#"
(ns my.lib)
(defn alpha [] :alpha)
(defn beta [] :beta)
(defn gamma [] :gamma)
(defn- hidden [] :hidden)
(def ^:private secret 1)
(defmacro twice [x] `[~x ~x])
"#;

const OTHER: &str = r#"
(ns my.other)
(defn delta [] :delta)
(defn epsilon [] :epsilon)
"#;

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in files {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
    dir
}

fn run(dir: &Path, main: &str, jit: &str, ir: &str) -> Output {
    let path = dir.join("main.cljc");
    std::fs::write(&path, main).unwrap();
    Command::new(env!("CARGO_BIN_EXE_cljrs"))
        .args(["--no-config", "--jit-threshold", jit, "--ir-threshold", ir])
        .args(["run", "--src-path"])
        .arg(dir)
        .arg(path)
        .output()
        .unwrap()
}

fn libs() -> tempfile::TempDir {
    project(&[("my/lib.cljc", LIB), ("my/other.cljc", OTHER)])
}

/// Run `main`, which must print `:ok`, in every tier.
fn passes(main: &str) {
    let dir = libs();
    for (jit, ir) in TIERS {
        let result = run(dir.path(), main, jit, ir);
        assert!(
            result.status.success(),
            "jit={jit} ir={ir}: {}\n{main}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&result.stdout).trim(),
            ":ok",
            "jit={jit} ir={ir}\n{main}"
        );
    }
}

/// Run `main`, which must fail with every string of `expected` on stderr.
fn fails(main: &str, expected: &[&str]) {
    let dir = libs();
    let result = run(dir.path(), main, "0", "0");
    let err = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success(), "{main} should fail");
    for e in expected {
        assert!(err.contains(e), "{main}: missing {e:?} in {err}");
    }
}

/// `body` asserted repeatedly inside a function, so the hot tiers run it.
/// `(assert (nil? (resolve …)))` checks stay at top level: `resolve` does not
/// work from a lowered function.
fn hot(header: &str, body: &str) -> String {
    let (body, top): (Vec<&str>, Vec<&str>) = body
        .lines()
        .flat_map(|line| line.split_inclusive(")))"))
        .partition(|part| !part.contains("(resolve "));
    format!(
        "{header}\n{}\n(defn check [] {} true)\n(dotimes [_ 200] (check))\n(println :ok)\n",
        top.concat(),
        body.concat()
    )
}

#[test]
fn use_refers_all_publics() {
    passes(&hot(
        "(ns t (:use clojure.set))",
        "(assert (= #{1 2} (union #{1} #{2})))",
    ));
    passes(&hot(
        "(ns t (:use my.lib))",
        "(assert (= [:alpha :beta :gamma] [(alpha) (beta) (gamma)]))
         (assert (= [1 1] (twice 1)))
         (assert (nil? (resolve 'hidden)))
         (assert (nil? (resolve 'secret)))",
    ));
}

#[test]
fn use_only_exclude_rename_and_as() {
    for only in ["[alpha]", "(alpha)"] {
        passes(&hot(
            &format!("(ns t (:use [my.lib :only {only}]))"),
            "(assert (= :alpha (alpha))) (assert (nil? (resolve 'beta)))",
        ));
    }
    passes(&hot(
        "(ns t (:use [my.lib :exclude [beta]]))",
        "(assert (= :gamma (gamma))) (assert (nil? (resolve 'beta)))",
    ));
    passes(&hot(
        "(ns t (:use [my.lib :rename {alpha a}]))",
        "(assert (= [:alpha :beta] [(a) (beta)])) (assert (nil? (resolve 'alpha)))",
    ));
    passes(&hot(
        "(ns t (:use [my.lib :only [alpha beta] :rename {beta b} :as l]))",
        "(assert (= [:alpha :beta :gamma] [(alpha) (b) (l/gamma)]))
         (assert (nil? (resolve 'gamma)))",
    ));
}

#[test]
fn use_prefix_lists_flags_and_reader_conditionals() {
    passes(&hot(
        "(ns t (:use (my lib [other :only [delta]]) :reload))",
        "(assert (= [:alpha :delta] [(alpha) (delta)])) (assert (nil? (resolve 'epsilon)))",
    ));
    passes(&hot(
        "(ns t (:use [my [lib :only [alpha]]] #?(:cljrs my.other :clj no.such)))",
        "(assert (= [:alpha :epsilon] [(alpha) (epsilon)]))",
    ));
}

#[test]
fn top_level_use() {
    passes(&hot(
        "(use 'my.lib)",
        "(assert (= :alpha (alpha))) (assert (nil? (resolve 'hidden)))",
    ));
    passes(&hot(
        "(ns t) (use '[my.lib :only [alpha]] '(my [other :rename {delta d}]))",
        "(assert (= [:alpha :delta :epsilon] [(alpha) (d) (epsilon)]))
         (assert (nil? (resolve 'beta)))",
    ));
}

#[test]
fn use_keeps_the_namespaces_own_vars() {
    passes(&hot(
        "(ns t) (defn alpha [] :mine) (use 'my.lib)",
        "(assert (= [:mine :beta] [(alpha) (beta)]))",
    ));
    passes(&hot(
        "(ns t (:use my.lib)) (defn alpha [] :mine)",
        "(assert (= :mine (alpha)))",
    ));
    // A local function called `use` is not the core one.
    passes(&hot(
        "(defn use [x] [:used x])",
        "(assert (= [:used 1] (use 1)))",
    ));
}

#[test]
fn a_bad_use_is_an_error() {
    fails("(ns t (:use [my.lib :only [nope]]))", &["nope", "my.lib"]);
    fails("(use '[my.lib :only [hidden]])", &["hidden", "public"]);
    fails("(ns t (:use [my.lib :rename {alpha}]))", &[":rename"]);
    fails("(ns t (:use [my.lib :bogus 1]))", &["bogus"]);
    fails("(ns t (:use no.such.ns))", &["no.such.ns"]);
}

#[test]
fn use_clojure_test_under_the_test_runner() {
    let dir = project(&[
        ("my/lib.cljc", LIB),
        (
            "my/lib_test.cljc",
            r#"
(ns my.lib-test
  (:use clojure.test
        [my.lib :only [alpha]]))
(deftest alpha-test
  (testing "alpha"
    (is (= :alpha (alpha)))
    (are [x y] (= x y)
      1 1
      2 2)
    (is (thrown? Exception (throw (ex-info "x" {}))))))
"#,
        ),
    ]);
    for (jit, ir) in TIERS {
        let result = Command::new(env!("CARGO_BIN_EXE_cljrs"))
            .args(["--no-config", "--jit-threshold", jit, "--ir-threshold", ir])
            .args(["test", "--src-path"])
            .arg(dir.path())
            .arg("my.lib-test")
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&result.stdout);
        let err = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "jit={jit} ir={ir}: {out}{err}");
        assert!(
            out.contains("4 passed") || out.contains("4 assertions"),
            "{out}{err}"
        );
    }
}
