# cljrs-runtime

The clojurust runtime: namespaces and environments, native `clojure.core`
builtins, the tree-walking interpreter, and the tiered (IR-accelerated)
evaluator.

**Status:** implemented. Stage 2 of
[`docs/crate-consolidation-plan.md`](../../docs/crate-consolidation-plan.md)
merged four packages into this one, one per module; Stage 3 gave it one
construction path and one dispatch path; Stage 6 deleted the four packages'
re-export shims, so these module paths are the only paths:

| Module | Former package | Responsibility |
|---|---|---|
| [`env`](#module-env) | `cljrs-env` | Namespace registry, vars, dynamic bindings, GC roots, loader, gas, policy |
| [`builtins`](#module-builtins) | `cljrs-builtins` | Native `clojure.core` functions plus the Clojure bootstrap source |
| [`interp`](#module-interp) | `cljrs-interp` | Tree-walking interpreter: special forms, macros, destructuring |
| [`tiered`](#module-tiered) | `cljrs-eval` | IR lowering, tier-1 IR interpreter, JIT dispatch state |

Use `cljrs_runtime::{env, builtins, interp, tiered}`. The `cljrs-env`,
`cljrs-builtins`, `cljrs-interp`, and `cljrs-eval` packages no longer exist.

Stage 3 added [`Runtime` / `RuntimeBuilder` / `ExecutionMode`](#runtime-construction)
at the crate root and removed the `GlobalEnv` callback seams: the `eval_fn`,
`call_cljrs_fn`, and `on_fn_defined` function pointers and the `compiler_ready`
flag are gone, replaced by an execution mode chosen at build time and a
[`TierState`](#execution-modes-and-tier-state) raised once when the bootstrap
finishes. The IR cache is now per-runtime instance state, and the cross-defn
registry is keyed by a counter-allocated `GlobalEnv::id` instead of the
environment's address.

---

The core bootstrap includes `lazy-cat`, `reductions`, `while`, `reset-vals!`,
and `swap-vals!`; the atom operations return the committed old and new values.

Protocol dispatch uses a specific type extension when present, and falls back to an `Object` extension for non-nil values. `nil` requires its own extension. `satisfies?` uses the same fallback; `extends?` and `extenders` report only direct extensions; the type of a `reify` form counts for `extends?` but not for `extenders`, as in Clojure.

## File layout

```
src/
  lib.rs                — crate root; declares the modules; re-exports Runtime,
                          RuntimeBuilder, BuildError, ExecutionMode, TierState
  mode.rs               — ExecutionMode (build-time choice) and TierState (live tiers)
  runtime.rs            — Runtime and RuntimeBuilder: the one construction path
  logging.rs            — (non-WASM) the gc/env/ir/jit tracing targets, the filters
                          that select them, and subscriber installation

  env/
    mod.rs              — module declarations; re-exports AsyncRuntime
    env.rs              — Env (lexical scope) and GlobalEnv (namespace registry, vars)
    error.rs            — EvalError / EvalResult and conversion helpers
    apply.rs            — apply_value: callee dispatch (fns, keywords, maps, sets,
                          vars, protocols, multimethods) and async dispatch
    apply_seq.rs        — `(apply f … tail)` for every tier, realizing only as
                          much of `tail` as choosing an arity needs
    callback.rs         — thread-local eval context for Rust→Clojure callbacks
    dynamics.rs         — dynamic var binding frames (binding, with-bindings*)
    gas.rs              — cooperative execution-credit metering
    gc_roots.rs         — GC root registration for the interpreter's Rust stack
    loader.rs           — namespace loading (require / load_ns) from source paths
    monitor.rs          — reentrant object monitors, fiber waiters, and carrier deadlock checks
    policy.rs           — capability policy for isolated transaction functions
    taps.rs             — tap> / add-tap registry
    async_hook.rs       — AsyncRuntime seam (`^:async` dispatch, fiber calls, blocking channel ops)
    depth.rs            — call-depth cap for ExecutionMode::NoGcTransaction
    vcs.rs              — VcsProvider trait (the runtime's git seam) and the
                          cljrs-project-backed ProjectVcs impl (`deps` feature)
    versioned.rs        — (non-WASM) versioned symbol/namespace resolution

  builtins/
    mod.rs              — module declarations; re-exports special::* and util::*
    builtins.rs         — the native fn registry (register_all) and BUILTIN_DOCS
    special.rs          — special-form stub vars and shared dispatch helpers
    chunk.rs            — chunked seqs: vector and integer-range chunks, chunk builtins
    form.rs             — reader-conditional resolution; form → value conversion
    util.rs             — shared argument-coercion and error helpers
    transients.rs       — transient collection builtins
    array_list.rs       — java.util.ArrayList-alike interop shim
    bitops.rs           — bit-and / bit-or / bit-shift-* and friends
    jvm_statics.rs      — numeric statics portable libraries use (`Long/MAX_VALUE`,
                          `Long/bitCount`, `Math/scalb`, …), interned like `Math/PI`
    new.rs              — (new Type ...) construction dispatch
    predicates.rs       — type predicates over the native representation (bytes?)
    regex.rs            — re-pattern / re-find / re-seq / re-matches
    taps.rs             — add-tap / tap> builtins over env::taps
    time.rs             — clock and duration builtins
    bootstrap.cljrs     — Clojure source evaluated into clojure.core at startup
    clojure_test.cljrs  — embedded clojure.test source
    experimental.cljrs  — embedded cljrs.core.experimental source (the future macro)

  interp/
    mod.rs              — module declarations
    eval.rs             — top-level eval dispatch; symbol/keyword/collection eval
    special.rs          — special-form evaluators (def, fn*, let*, loop*, try, ns, …)
    apply.rs            — eval_call: macro expansion, native dispatch, recur trampoline
    arity.rs            — fresh arity ID generator
    destructure.rs      — pattern destructuring (vector, map, & rest)
    macros.rs           — macro expansion helpers
    method_impl.rs      — inline deftype / defrecord / reify method impls, one arity per body
    reify.rs            — `(deftype* Name :reify …)`: an instance that carries its own methods
    syntax_quote.rs     — syntax-quote (backtick) expansion
    virtualize.rs       — let-chain virtualization: assoc/conj chains → transients
    versioned.rs        — (non-WASM) tree-walker entry point for versioned resolution

  tiered/
    mod.rs              — re-exports; load_prebuilt_ir
    apply.rs            — IR-aware dispatch: JIT → IR cache → tree-walk fallback
    ir_interp.rs        — tier-1 IR interpreter over a VarId→Value register file
    ir_cache.rs         — IrCache: per-runtime cache of lowered IR keyed by arity ID
    lower.rs            — orchestrates the pure-Rust cljrs_ir::lower pipeline
    lower_worker.rs     — background IR-lowering worker thread ("cljrs-ir-lower")
    sync.rs             — observable/pausable worker state: idle tracking, phase checkpoints (#510)
    defn_registry.rs    — cross-defn IR registry and invalidation edges
    jit_state.rs        — JitState: per-runtime JIT counters, native-fn table, epochs, OSR slots
    tiers.rs            — Tiers: one runtime's IrCache + JitState, and the index of live ones
    backend.rs          — JitBackend: the seam a compiler installs on a runtime

tests/
  common/mod.rs                    — one runtime per test thread, one namespace per
                                     case: `shared_globals`, `fresh_env`,
                                     `fresh_env_in(mode)`, `reset_env_in(mode, ns)`,
                                     `eval_in`, `eval_fresh`. Property suites use it
                                     instead of building a runtime per case
  runtime_startup_canary.rs        — the one suite that still pays for a runtime on
                                     purpose: asserts a build stays under 150ms in
                                     debug (best of five), so a startup regression
                                     fails with a number rather than as CI getting
                                     slower
  collection_predicate_parity.rs   — coll?/map?/sequential?/associative?/counted?/
                                     seqable?/record? as a table, against Clojure's
                                     answers, over record, deftype, reify and the
                                     built-in kinds
  bigdecimal_hash.rs               — `1M`/`1.0M`: equal decimals hash equally; map/set
                                     lookup, assoc, dissoc before and after growth (#512)
  shared_dag_hash.rs               — shared collections as map, set, and memoize keys,
                                     plus deduplication, hash laws, and lazy mutation (#531)
  value_laws.rs                    — deterministic and generated value equality, hashing,
                                     collection updates and sorted comparison laws (#519)
  closure_body_sharing.rs          — re-evaluating a `fn` literal shares its body
                                     `Arc` across instances while captures, arity ids
                                     and `::kw` param resolution stay per instance, and
                                     the body is GC-charged once per site (#537)
  lazy_thrown_identity.rs          — an `ex-info` thrown while a lazy seq or
                                     delay realizes is caught as the original
                                     value (`ex-message` / `ex-data` exact) through
                                     reduce, into+xform, doall, seq, deref, in
                                     TreeWalk and Tiered; a cached failure
                                     re-throws the identical value
  lazy_head_retention_probe.rs     — `#[ignore]`d diagnostic: forces GC while consuming
                                     a lazy seq and prints live object counts per
                                     consumer (`PROBE_CASE=reduce|loop|fn|recur|retained`,
                                     run with `--ignored --nocapture`) (#537)
  call_frame_liveness.rs           — asserting form of that probe: `reduce` (2/3-arg,
                                     alias, heap accumulator), fn `recur` and a final
                                     `loop` keep live counts flat; globals, later uses,
                                     captures, `finally` and non-final loops still retain
                                     the head; reduce/recur edge cases (TreeWalk and
                                     TieredNoJit) (#538)
  callback_result_retention.rs     — `sort-by` keys built by a keyfn survive a comparator
                                     that collects (callback results are re-rooted in
                                     the native caller's allocation frame)
  into_transducer_gc.rs            — `(into to xform from)` survives collection between
                                     reducing steps over a lazy input (#420)
  no_gc_eval.rs                    — (no-gc) arithmetic, def provenance, region stack
  mutator_state.rs                 — virtual threads Phase 0: MutatorState save/restore
                                     between two live evaluations on one thread keeps
                                     bindings, output capture and eval context apart
  versioned_resolution.rs          — versioned resolution against a real git fixture
  vcs_provider.rs                  — the VcsProvider seam: default provider, degradation
                                     with none installed, signature-check routing and
                                     cache invalidation on provider/trust-set change
                                     (passes with and without the `deps` feature)
  require_spec_reader_conditional.rs — reader conditionals in ns require specs
  reader_cond_cljrs_feature.rs     — `:cljrs` (canonical) and `:rust` (alias) select alike; clause order
                                     decides against `:default`; deftype field
                                     vector from a conditional (malli shape)
  refer_clojure.rs                 — `(:refer-clojure ...)` narrowing of the core refer
  sorted_key_compare.rs            — sorted-map/sorted-set keys use `compare`'s policy:
                                     incomparable keys error on build and update,
                                     the old collection survives (issue #514)
  core_shadows.rs                  — core_shadowed_names: what a namespace binds
                                     instead of clojure.core (issue #337)
  declare_macro.rs, doc.rs, gas_meter.rs, into_seq_target.rs, map_entry.rs,
  defrecord_method_fields.rs       — defrecord fields in scope in an inline
                                     protocol method body; params shadow them
  deftype_types.rs                 — deftype: positional ctor, `.-field`, protocol
                                     impls, and mutable fields written with `set!`
  syntax_quote_bare_symbols.rs     — syntax quote leaves `&`, interop (`.method`) and
                                     class names with their package unqualified
  local_shadows_core_macro.rs      — a local hides the core macro or special form of
                                     its name; core macros and syntax-quoted code
                                     never mean a local of the caller
  assoc_conj_chain.rs              — a `let` chain of `assoc`/`conj` gives what the
                                     calls as written give
  ns_part_resolution.rs            — one alias-resolution rule: an alias and
                                     a full namespace name agree for symbols,
                                     `var`, macros, syntax-quote, `binding`
                                     and protocol names, and an absent ns part
                                     means the current namespace (each test
                                     fails when the arm it names is stubbed)
  qualified_protocol_impl.rs       — a qualified protocol name in an impl position
                                     (defrecord/deftype/reify/extend-*) resolves
                                     through its own namespace
  defmulti_attr_map.rs             — `defmulti`'s four head shapes (docstring
                                     and/or attr map before the dispatch fn),
                                     and the metadata precedence between them:
                                     docstring beats attr map beats `^` marks
                                     on the name

  defmethod_cross_ns.rs            — `defmethod` on a multimethod owned by
                                     another namespace, named through a
                                     `:require :as` alias, in full, or via
                                     `:refer`; privacy refused, and version
                                     pins refused in either half of the name
                                     (`mylib/render@sha` and an alias pointing
                                     at the namespace `mylib@sha`)
  named_fn_identity.rs, ns_metadata.rs, partition_arities.rs, reduce_kv.rs, shared_atom.rs,
  symbolic_nan.rs, threading_macros.rs, auto_gensym.rs, auto_keyword_macro.rs,
  assoc_in_metadata.rs, empty_metadata.rs, into_metadata.rs, vec_metadata.rs,
  defonce_metadata.rs, defonce_metadata_properties.rs,
  core_557.rs                     — core semantics regression tests
  auto_resolution_properties.rs   — tree-walker behavior
  gas_meter_ir.rs, versioned_ir.rs, partition_ir.rs, destructure_lowering.rs,
  osr_transfer.rs, region_phi_uaf.rs — tiered behavior
  history/mod.rs                   — execution-history differential harness and
                                     its deterministic matrix (issue #510):
                                     histories of define / capture / promote /
                                     rebind / pause-worker / observe steps,
                                     replayed under several tier configs and
                                     checked against explicit expectations and
                                     each other
  tier_histories.rs                — the matrix under tree-walk, background IR
                                     and the default tiered path
  tier_histories_eager.rs          — the matrix under forced eager lowering
                                     (process-wide switch, own binary); the
                                     native-JIT run is
                                     cljrs-compiler/tests/tier_histories_jit.rs
  loop_binding_scope.rs            — `loop` initializers see earlier loop-locals
                                     and `recur` rebinds in parallel, in the
                                     tree-walker and the IR tier (issue #477)
  deftype_mutable_tiered.rs        — deftype mutable-field writes under forced
                                     eager IR lowering: the lowerer must decline
                                     a `set!` on a local (own binary — it flips
                                     the process-wide eager-lowering switch)
  dispatch_family_expansion.rs     — the bootstrap macros and
                                     `cljrs_ir::lower::DISPATCH_FAMILY` pinned
                                     against each other: every primitive a
                                     surface datatype form expands THROUGH must
                                     be a family member
  datatype_in_fn_tiered.rs         — `deftype`/`defrecord`/`reify` inside a
                                     function body under forced eager lowering:
                                     lowering sees the EXPANDED body, so the
                                     name it must decline on is `deftype*` (own
                                     binary — forced eager lowering)
  portable_library_support.rs      — what portable libraries expect of
                                     `clojure.core`, found by loading
                                     `clojure.test.check`, in the tree-walker and
                                     the IR tier (own binary — forced eager
                                     lowering)
  destructure_or_default_eager.rs  — `:or` destructuring defaults are evaluated
                                     eagerly (`(get m :k default)`), identically
                                     in the tree-walker and the IR tier (own
                                     binary — forced eager lowering; issue #363)
```

---

## Runtime construction

One path builds a runtime. Execution mode, source paths, GC configuration, and
embedded namespace sources are builder inputs; extensions install themselves
into a finished runtime.

```rust
use cljrs_runtime::{ExecutionMode, Runtime};

let runtime = Runtime::builder()
    .execution_mode(ExecutionMode::Tiered)
    .source_paths(paths)
    .gc_config(config)
    .build()?;
cljrs_stdlib::install(&runtime);
```

### `Runtime`

A cheap, cloneable handle. All instance state lives in the shared `GlobalEnv`,
so clones name the same runtime rather than a new one.

```rust
pub fn builder() -> RuntimeBuilder;
/// Adopt an existing environment (AOT harness, embedding host, package loader).
pub fn from_globals(globals: Arc<GlobalEnv>) -> Runtime;
pub fn globals(&self) -> &Arc<GlobalEnv>;
pub fn into_globals(self) -> Arc<GlobalEnv>;
pub fn env(&self, ns: &str) -> Env;
pub fn execution_mode(&self) -> ExecutionMode;
pub fn tier_state(&self) -> TierState;
```

### `RuntimeBuilder`

```rust
pub fn execution_mode(self, mode: ExecutionMode) -> Self;   // default Tiered
pub fn source_paths(self, paths: Vec<PathBuf>) -> Self;
pub fn gc_config(self, config: Arc<GcConfig>) -> Self;
pub fn gc_config_from_env(self, enabled: bool) -> Self;     // default true
pub fn register_gc_roots(self, enabled: bool) -> Self;      // default true
pub fn builtin_source(self, ns: impl Into<String>, src: &'static str) -> Self;
pub fn eager_clojure_test(self, enabled: bool) -> Self;     // default false
pub fn build(self) -> Result<Runtime, BuildError>;
```

`build` registers native `clojure.core`, evaluates `bootstrap.cljrs`, sets up
the `user` namespace, registers and evaluates `cljrs.core.experimental` (not
referred into `user`), applies GC and source-path configuration, and finally
raises the tier state — the bootstrap itself always tree-walks, because nothing
can be lowered before `clojure.core` exists. `BuildError::EmbeddedSource` is
returned when an embedded source fails to *parse* (the binary's own text is
broken); an individual bootstrap form that fails to evaluate is reported on
stderr and skipped, as before.

The GC root tracer registered by `register_gc_roots` holds a **weak** handle to
the environment, so a runtime that is dropped stops being a root instead of
keeping itself alive forever through the heap's tracer list.

## Execution modes and tier state

`ExecutionMode` is chosen once, at build time, and never changes: it selects the
function-call path. Before Stage 3 each mode was a different `fn` pointer stored
in `GlobalEnv`, and those pointers existed only to let the tree walker reach
the tiered evaluator across a package boundary. With both in one package the mode is
data and the dispatch is a direct call.

| Mode | `GlobalEnv::call_cljrs_fn` routes to | Target tier |
|---|---|---|
| `TreeWalk` | `interp::apply::call_cljrs_fn` | `TreeWalk` |
| `Tiered` (default) | `tiered::apply::call_cljrs_fn` | `Jit` |
| `TieredNoJit` | `tiered::apply::call_cljrs_fn` | `Ir` |
| `NoGcTransaction` | `env::depth::call_cljrs_fn` | `TreeWalk` |

`TierState` is the *current* state of that mode, and it does change. It starts
at `TreeWalk` and the builder raises it once to the mode's target tier when the
bootstrap finishes. It replaces the `compiler_ready` flag, which said only
"not tree-walk" and could not distinguish the IR interpreter from native JIT
dispatch — `TieredNoJit` stops at Tier 1 even with a JIT backend linked in.
`CLJRS_NO_IR` pins any runtime at `TreeWalk`.

```rust
pub enum ExecutionMode { TreeWalk, Tiered, TieredNoJit, NoGcTransaction }
impl ExecutionMode {
    pub fn target_tier(self) -> TierState;
    pub fn is_tiered(self) -> bool;
}

pub enum TierState { TreeWalk = 0, Ir = 1, Jit = 2 }
impl TierState {
    pub fn ir_enabled(self) -> bool;   // >= Ir
    pub fn jit_enabled(self) -> bool;  // == Jit
}
```

### `logging` (non-WASM)

Diagnostic logging is `tracing`, not an API of this crate: the runtime, GC, and
compiler emit under four **targets** — `gc`, `env`, `ir`, `jit` — with plain
`tracing::debug!` / `tracing::trace!`. This module only builds the filter that
selects them, so the CLI and a generated AOT harness agree by construction. An
embedding host can ignore all of it and install its own subscriber.

```rust
pub const FEATURE_TARGETS: &[&str];   // ["gc", "env", "ir", "jit"]
pub const NOISY_TARGETS:   &[&str];   // cranelift_*, regalloc2 — pinned to warn

/// Everything at `default`, codegen crates at `warn`, FEATURE_TARGETS pinned
/// OFF — a blanket `--debug` must not turn the firehoses on.
pub fn base_filter(default: impl Into<LevelFilter>) -> Targets;

/// Fold one `-X` / `CLJRS_X_FLAG` spec (`debug:gc,jit`) into a filter.
pub fn apply_x_flag(filter: Targets, spec: &str) -> Result<Targets, String>;

/// Let `RUST_LOG` replace `base`. An unparseable value is reported on stderr
/// and `base` is kept: `RUST_LOG` is the ecosystem's variable, so a value we
/// reject may not be aimed at us, and degrading to the host's default beats
/// both silence and a hard failure. Both hosts use this, so a bad `RUST_LOG`
/// means the same thing to the CLI and to an AOT binary.
pub fn apply_rust_log(base: Targets) -> Targets;

/// Install `filter` globally, formatting to stderr. Idempotent.
pub fn init(filter: Targets);

/// What a generated AOT harness calls. Enables nothing unless `CLJRS_X_FLAG`
/// or `RUST_LOG` asks. `CLJRS_X_FLAG` is ours alone and has one meaning, so an
/// unparseable value is an `Err` (the harness reports it and exits 2) rather
/// than being ignored — matching `cljrs -X`, and never leaving someone who
/// asked for diagnostics silently without them.
pub fn init_from_env() -> Result<(), String>;
```

---

## Module `env`

### `env` submodule

`Env` is a lexical scope chained to a parent; `GlobalEnv` is one runtime
instance's namespace registry (namespaces, interned vars, source paths,
refer/alias tables, the version cache) plus its execution mode, tier state,
IR cache, and identity.

```rust
/// Raw constructor: no builtins, no bootstrap. Use Runtime::builder().
pub fn GlobalEnv::new(execution_mode: ExecutionMode) -> Arc<GlobalEnv>;

/// Process-unique identity, allocated from a counter. Scopes the cross-defn
/// registry and the IR cache index. Not the Arc's address: an address is
/// unique only while its allocation is live, so a dropped runtime could hand
/// its key to the next one and let it inherit the dead runtime's IR.
pub fn id(&self) -> u64;

pub fn execution_mode(&self) -> ExecutionMode;
pub fn tier_state(&self) -> TierState;
pub fn set_tier_state(&self, tier: TierState);   // raise only (fetch_max)
pub fn ir_enabled(&self) -> bool;                // tier_state().ir_enabled()
pub fn ir_cache(&self) -> &Arc<tiered::ir_cache::IrCache>;

/// The single evaluation and function-call entry points. `eval` always runs
/// the tree walker; `call_cljrs_fn` matches on the execution mode; and
/// `on_fn_defined` eagerly lowers only for a tiered runtime with IR live.
pub fn eval(&self, form: &Form, env: &mut Env) -> EvalResult;
pub fn call_cljrs_fn(&self, f: &CljxFn, args: &[Value], env: &mut Env) -> EvalResult;
/// Same dispatch, taking the argument vector: the callee becomes its only
/// owner, so a parameter its body stops using (a lazy-seq head replaced by
/// `recur`) is collectable. Only the tree walker takes ownership; compiled
/// tiers borrow it while it is rooted. `Env::call_cljrs_fn_owned` forwards here.
pub fn call_cljrs_fn_owned(&self, f: &CljxFn, args: Vec<Value>, env: &mut Env) -> EvalResult;
/// Enter the variadic arity with `(fixed…, rest)`; `rest` is bound unrealized.
pub fn call_cljrs_fn_packed(&self, f: &CljxFn, args: Vec<Value>, env: &mut Env) -> EvalResult;
pub fn on_fn_defined(&self, f: &CljxFn, env: &mut Env);

/// The namespace a qualified symbol's `ns` part names: a `:require … :as`
/// alias wins, anything else is taken literally.  This is the ONE definition
/// of that rule; every construct that resolves a qualified name reads it.
/// `Env::resolve_ns_part` is the same rule relative to that env's
/// `current_ns`, and `Env::resolve_ns_or_current` adds the absent-ns-part
/// case.  Callers relative to something else — `resolve`, which follows the
/// `*ns*` dynamic var, and versioned resolution, which follows a defining
/// namespace — name it here instead of open-coding the lookup.
///
/// Note what this is NOT: `eval_symbol`'s privacy check and versioned-symbol
/// routing sit *after* its call to this, and remain its own.
pub fn resolve_ns_part_in(&self, current_ns: &str, ns_part: &str) -> Arc<str>;

/// Copy `src_ns`'s interns into `dst_ns` as refers.  Both are *explicit*
/// refers (`(:require [x :refer :all])` / `:refer [...]`) and are never
/// narrowed by `dst_ns`'s `ReferClojureFilter` — matching
/// `clojure.core/refer`, where naming a namespace explicitly re-maps even
/// names an earlier `refer-clojure` left out.
pub fn refer_all(&self, dst_ns: &str, src_ns: &str);
pub fn refer_named(&self, dst_ns: &str, src_ns: &str, names: &[Arc<str>]);

/// `use`: refer `src_ns`'s publics, narrowed by `filter`. A name `dst_ns`
/// interns is left alone; a missing or private name in `:only` is an error.
pub fn refer_use(&self, dst_ns: &str, src_ns: &str, filter: &UseFilter) -> Result<(), String>;

/// The automatic `clojure.core` refer every namespace starts with, narrowed
/// by `dst_ns`'s `ReferClojureFilter`.  This — not `refer_all` — is what
/// runtime init, the loader, `in-ns`, `ns` and versioned-namespace setup use
/// to seed a namespace with core.
pub fn refer_core(&self, dst_ns: &str);

/// Install (or, with `None`, remove) the `(:refer-clojure ...)` filter for
/// `dst_ns` and re-apply the automatic core refer under it.  Refers inherited
/// from `clojure.core` are dropped and re-added under one lock, so a filter
/// installed after the namespace was pre-referred takes effect without
/// exposing a half-referred namespace to a concurrent reader.  Errors when
/// the filter names something `clojure.core` does not define (`:only`,
/// `:rename`) or would refer two core names under one local name.
pub fn set_refer_clojure_filter(
    &self,
    dst_ns: &str,
    filter: Option<ReferClojureFilter>,
) -> Result<(), String>;

/// Names `ns_name` resolves to something other than `clojure.core`'s var of
/// the same name: its own interns, refers from other namespaces (or of a
/// renamed core var), and names a `(:refer-clojure ...)` filter keeps out of
/// the automatic core refer.  The IR lowerer must not inline these as core
/// builtins — see `tiered::lower::core_shadows_for` and issue #337.
pub fn core_shadowed_names(&self, ns_name: &str) -> HashSet<Arc<str>>;
/// The `alias -> namespace` table of `ns_name` (empty if it does not exist).
pub fn ns_aliases(&self, ns_name: &str) -> Vec<(Arc<str>, Arc<str>)>;
```

`:exclude` stays permissive where `:only`/`:rename` are validated: it is
subtractive, so excluding a name core does not define is harmless and keeps a
file portable across core versions.  The collision check is stricter than Clojure,
which warns (`Namespace.checkReplacement`) and then lets whichever mapping
`(keys (ns-publics ...))` yields last win.

### `depth` submodule

The call-depth cap for `ExecutionMode::NoGcTransaction`. Every interpreted
application consumes real Rust stack, so an unbounded recursion inside a
transaction would overflow the host thread's stack and abort the process.
`DepthGuard::install(limit)` scopes a thread-local budget to one invocation;
`call_cljrs_fn` refuses to nest past it and returns
`EvalError::Runtime(DEPTH_EXCEEDED_MSG)`. This is the one call-path override
that survived Stage 3 — as a runtime-owned mode rather than a `GlobalEnv` hook
installed by `cljrs-tx`.

### `error` submodule

`EvalError` / `EvalResult` are the evaluator's error types. Helpers:

- `EvalError::to_error_value(self) -> Value` — convert an error into a Clojure
  error *value*; `Thrown` is returned unchanged, anything else is wrapped in a
  fresh `ExceptionInfo`
- `eval_error_to_thunk_error(error: EvalError) -> ValueError` — the error a
  `Thunk::force` implementation returns: `EvalError::Cancelled` stays
  `ValueError::Cancelled` (so lazy cells leave the thunk pending instead of
  caching it); `EvalError::Thrown(v)` stays `ValueError::Thrown(v)` (so the
  lazy cell caches and re-throws the original exception, keeping `ex-message`
  / `ex-data`); every other error becomes `ValueError::Other(message)`.
  Compiled-code thunks (`rt_lazy_seq` in `cljrs-compiler`) keep `Thrown` the
  same way.
- `realize_error_to_eval_error(error: ValueError) -> EvalError` — a
  `LazySeq::try_realize` / `Delay::force` error as an `EvalError::Runtime`,
  keeping `ValueError::Cancelled` as the uncatchable `EvalError::Cancelled`
  and `ValueError::Thrown(v)` as `EvalError::Thrown(v)`.
- `value_error_to_eval_error(err: ValueError) -> EvalError` — surface a builtin's
  `ValueError` as a *catchable* `EvalError::Thrown(Value::Error(..))`, preserving
  the original variant and its plain message (no `runtime error:` prefix) so
  `(catch :default e ..)` / `ex-message` / `ex-data` behave the same as for a
  user `throw` / `ex-info`. A `ValueError::Thrown` re-surfaces the exact value.
  `ValueError::GasExhausted`, `ValueError::Cancelled`, and
  `ValueError::MemoryLimitExceeded` map to their
  uncatchable `EvalError` counterparts (the latter also clears the thread's
  runtime-fault slot).

`EvalError::MemoryLimitExceeded(cljrs_gc::MemoryLimitExceeded)` (governor
Phase 4, strict mode) reports a governed allocation the process governor
refused when a collection did not bring committed memory back within the hard
limit.  It is fixed-size, `try`/`catch` does not intercept it, and the
tree-walker, the Tier-1 IR interpreter, and the native-code entry seams
(`tiered::apply`, OSR) all report it the same way.  `callback::invoke` maps it
to `ValueError::MemoryLimitExceeded` and confirms it in the runtime-fault slot,
so a compiled caller that drops the error still reports it at the seam.  The
error-value helpers above allocate with `GcPtr::new_critical`, so building an
error may use the critical reserve.

### `gas` submodule

Cooperative execution-credit metering shared dynamically across tree-walker,
IR-interpreter, and JIT callbacks. `GasMeter::new(credits)` creates a shared
budget, `GasGuard::install(meter)` scopes it to the current evaluation thread,
`active_meters() -> Vec<Arc<GasMeter>>` and `install_meters(&[Arc<GasMeter>])`
propagate complete nested scopes to async polls, `charge(cost) -> bool` consumes
an all-or-nothing checkpoint, and
`take_exhausted() -> bool` transfers a native-tier exhaustion signal back to
the evaluator. `EvalError::GasExhausted` is the dedicated caller-facing error.
Fiber cancellation is the separate, equally uncatchable `EvalError::Cancelled`.
Exhaustion state is scoped per guard, so an exhausted inner evaluation cannot
poison a healthy outer evaluation after the inner guard drops.

On targets that support unwinding, `with_native_work(operation)` meters native
traversals in `hash`, `=`, and `compare`, including optimized equality. It
charges one credit for each visit to a value or collection slot. It charges in
batches of 64 visits and charges any remaining visits at completion.
Primitive array hashes release the array lock before they propagate exhaustion.
On `panic=abort` targets, these operations have an interrupt checkpoint at completion.

The same checkpoints observe interrupt flags. `InterruptFlag` is an
`AtomicBool` paired with its own wake `Event` (`InterruptFlag::new(set: bool)`,
`is_set() -> bool`, `request()`). `InterruptGuard::install(flag:
Arc<InterruptFlag>)` scopes a flag to an evaluation on the current thread;
raising it from any thread fails the next `charge`, and `interrupt_requested()
-> bool` tells an interrupt from real exhaustion. `active_interrupts() ->
InterruptFlags` (`Arc<[Arc<InterruptFlag>]>`, an O(1) snapshot shared rather
than copied) captures the installed flags where an async task or fiber is
spawned, and `InterruptScope::enter(&flags)` makes them the only flags observed
for the duration of one poll (restoring the previous ones on drop), so a task
answers only to an interrupt of the evaluation that spawned it.

A fiber parked on a wait reaches no checkpoint, so raise interrupts with
`InterruptFlag::request` (or `request_interrupt(flag: &InterruptFlag)`): it sets
the flag and wakes only the waits parked under that flag, not every parked
fiber in the process. `async fn interrupted(flags: &[Arc<InterruptFlag>])`
completes once any of `flags` is set (never, for an empty slice), listening only
on those flags' events; fiber parks race it against the awaited event and
unwind as `Cancelled` when it wins.

### `policy` submodule

Dynamic capability policy used by isolated transaction functions.
`TransactionPolicyGuard::install()` denies filesystem and output operations,
clocks, randomness, process-global mutable facilities, blocking/concurrency,
versioned namespace loading, and Rust object construction. `check_native`,
`check_special`, and `check_versioned_lookup` are enforced at the interpreter's
final dispatch seams. `next_transaction_gensym()` supplies an invocation-local
deterministic sequence for syntax-quote hygiene. Violations return
`EvalError::ForbiddenEffect(String)`.

### `vcs` submodule

The runtime's seam to version control. Everywhere the interpreter would touch
git — locating a source file's repository, reading a file out of history,
checking a commit signature — it goes through a `VcsProvider` trait object held
by `GlobalEnv`, rather than calling `cljrs-project::vcs` directly. That is what
lets the `deps` feature (see [Features](#features)) drop gitoxide, rPGP and
`ssh-key` from an embedding without the rest of the runtime noticing.

```rust
pub trait VcsProvider: Send + Sync {
    /// Walk up from `start` to the enclosing git working-tree root.
    fn find_repo_root(&self, start: &Path) -> Option<PathBuf>;
    /// Read `rel_path` (relative to `repo_root`) as of `commit`.
    fn file_at_commit(&self, repo_root: &Path, rel_path: &str, commit: &str)
        -> Result<String, String>;
    /// Ok only when `commit` carries a valid signature by a trusted key.
    fn verify_commit_signature(&self, repo_root: &Path, commit: &str)
        -> Result<(), SignatureFailure>;
    /// Install the trusted-signer key set, replacing any previous one;
    /// returns the number of keys loaded.
    fn load_trusted_signers(&self, signers: &[TrustedSigner]) -> usize;
}

/// Untrusted → EvalError::CommitSignatureVerificationFailed;
/// Error     → EvalError::Runtime.
pub enum SignatureFailure {
    Untrusted { commit: String, reason: String },
    Error(String),
}

/// What `GlobalEnv::new` installs: `Some(ProjectVcs)` with the `deps` feature
/// on a native target, `None` otherwise.
pub fn default_provider() -> Option<Arc<dyn VcsProvider>>;

/// `cljrs-project`-backed implementation (`deps` feature, non-WASM).  Owns the
/// trusted-key set, which used to be the `GlobalEnv::trusted_keys` field.
pub struct ProjectVcs { /* … */ }
```

On `GlobalEnv`:

- `vcs(&self) -> Option<Arc<dyn VcsProvider>>` — the installed provider.
  Callers must degrade gracefully: `None` means "this file is not in a git
  repository".
- `set_vcs_provider(&self, Option<Arc<dyn VcsProvider>>)` — supply your own
  implementation, or pass `None` to strip git access from a sandboxed host.
  Drops every cached signature verdict: those were reached by the outgoing
  provider under its trust set, so carrying them over would let a permissive
  provider launder an approval for source a stricter one would reject.
- `invalidate_signature_cache(&self)` — forget those verdicts explicitly.
  `load_trusted_signers` calls it too, since a new key set invalidates
  conclusions drawn under the old one.

Callers: `loader::do_load` (records a namespace's repo root),
`versioned::versioned_source_available` and `versioned::fetch_versioned_source`,
and `GlobalEnv::check_commit_signature` / `load_trusted_signers`.

### `versioned` submodule (non-WASM)

Shared versioned-symbol/namespace resolution service used by **every**
execution tier (tree-walker, IR interpreter, JIT/AOT `rt_load_global*`
bridges). Resolving `ns/name@commit` ensures the immutable versioned
namespace `"ns@commit"` is loaded — from an embedded builtin source first,
falling back to fetching the file from git history — then performs a plain
`lookup_in_ns("ns@commit", name)`. Native (Rust-backed) symbols with no
Clojure source fall back to the HEAD implementation. Public API:

- `resolve_versioned_value(globals, defining_ns, ns_part, name, commit) -> EvalResult<Value>`
  — full resolution: alias handling, lazy namespace load, native HEAD fallback
- `ensure_versioned_ns_loaded(globals, base_ns, commit) -> EvalResult<Arc<str>>`
  — idempotent load of `"base_ns@commit"` (same cycle/cross-thread coordination
  as the unversioned loader); returns the versioned namespace name
- `base_ns_name(ns: &str) -> &str` — strip a trailing `@<commit>` suffix

Sources fetched from git are recorded in `GlobalEnv::versioned_sources`
(`record_versioned_source` / `versioned_sources_snapshot`) so the AOT
compiler can embed them in produced binaries.
`pin_if_available(globals, base_ns, commit) -> EvalResult<bool>` is the AOT
discovery hook: force-loads a pin when its source is locatable, skips
otherwise.  `GlobalEnv::set_versioned_offline(true)` (called by AOT harness
binaries) restricts versioned loading to embedded sources — a missing
embedding fails with a clear "was not embedded at compile time" error
instead of fetching from git.

Native (Rust-backed) packages get a **verified HEAD binding**: the fallback
checks the pin against `GlobalEnv::native_provenance` (recorded via
`set_native_provenance` / `Registry::set_provenance`; prefix-match in either
direction for abbreviated hashes).  Mismatching or missing provenance warns
once per pin (`provenance_warned`), or errors when
`set_enforce_native_versions(true)` is set (`--enforce-native-versions`,
cljrs.edn `:enforce-native-versions`).

Opt-in pinned native code: `GlobalEnv::set_pinned_native_loader` installs a
`PinnedNativeLoader` callback (provided by the CLI); the resolver
consults it before the HEAD fallback, and a successful load redirects the
lookup into the freshly registered `"<ns>@<commit>"` namespace.

Plain `require` of a native dep: `GlobalEnv::set_native_require_loader`
installs a `NativeRequireLoader` callback (also provided by the CLI).
The unversioned namespace loader (`loader::do_load`) consults it when a
`require`d namespace has no Clojure source on the source path; a successful
load registers a `:rust/load :dylib` dep's exports into the **unversioned**
namespace (built at the dep's pinned `:git/sha`), so a plain
`(require '[my.native.lib :as l])` of a pure-native package succeeds.

AOT-compiled namespaces: the binary produced by `cljrs compile` registers a
`CompiledNsLoader` per required namespace via
`GlobalEnv::register_compiled_ns_loader`.  `loader::do_load` checks
`GlobalEnv::compiled_ns_loader` **first** — before builtin source, disk, and
native fallbacks — and, when one is present, runs it instead of interpreting
Clojure source.  The loader evaluates the namespace's small interpreted
preamble (its `ns`/`require` form and any `defmacro`/protocol/multimethod
definitions) and then calls the namespace's natively compiled initializer, so
the bulk of a required namespace runs as machine code rather than being
tree-walked at startup.  `*ns*` is saved/restored around the loader so the
caller's namespace is undisturbed.

### `gc_roots` submodule

Manages GC root registration for the interpreter's Rust call stack. Public API:

- `push_env_root(env: &Env) -> EnvRootGuard` — registers an `Env` pointer as a GC root; guard removes on drop
- `root_value(val: &Value) -> ValueRootGuard` — registers a single `Value` pointer as a GC root
- `root_values(vals: &[Value]) -> ValueRootGuard` — registers a slice of `Value` pointers as GC roots
- `ValueRootGuard` removes its own entry on drop (not the top one), so guards held across `await`s by different `LocalSet` tasks may drop in any order
- `root_option_values(vals: &[Option<Value>]) -> OptionValueRootGuard` — registers an `Option<Value>` slice (e.g. IR register file)
- `gc_safepoint(env: &Env) -> EvalResult<()>` — interpreter-level safepoint: parks if collection in progress, or initiates collection on memory pressure; then resolves the thread's pending memory fault (`cljrs_gc::resolve_runtime_fault`) and returns `EvalError::MemoryLimitExceeded` if committed memory is still above the hard limit.  In both builds it also checks the fiber stack margin and yields whenever its time slice expires. It roots the environment only when the scheduler will yield. Runtime locks, borrowed mutator slots, and critical sections defer automatic yields in every build. Under `no-gc` the collection step is omitted
- `check_memory_fault() -> EvalResult<()>` — the fault check alone (used at the native-code entry seams)
- `force_collect(env: &Env)` — immediately initiates a GC collection bypassing memory-pressure threshold
- `async_gc_pending() -> bool` — whether `async_gc_collect` has work (a GC request or a configuration cancellation in progress); also services a pending governor credit recall. The async GC service suspends while it is `false`. Always `false` under `no-gc`
- `async_gc_collect()` — services a pending GC request from a Tokio `LocalSet` task at a cooperative yield point; safe to call when no other tasks are polling, so thread-local root stacks are stable and fully describe all suspended-task `GcPtr`s
- `set_stw_reclaim_hook(f)` — registers a stop-the-world reclaim hook; multiple hooks may be registered and each runs (in registration order) inside the STW guard at the tail of every collection (`force_collect`, `gc_safepoint`, `async_gc_collect`), when all mutator threads are parked.  Registrants: the compiler's JIT code cache frees superseded native code (Phase 10.2); the `tiered` lowering worker sweeps idle Tier-1 IR (Phase 10.7)

The root shadow stacks (`ENV_ROOTS`, `VALUE_ROOTS`, `OPTION_VALUE_ROOTS`) are
per-mutator state: like `BINDING_STACK`, `EVAL_CONTEXT`, `CALL_DEPTH`, the gas
stacks, the transaction policy, `OUTPUT_CAPTURE`, `BIG_DECIMAL_SCALE`,
`WATCH_ERROR`, `IR_LOWERING_ACTIVE` and the JIT active-frame stack, they are
registered with `cljrs_gc::mutator_slot!` so a fiber scheduler can swap them
with `cljrs_gc::mutator::MutatorState` (docs/virtual-threads-plan.md).
Saved states register weakly with the isolate. Their slot callbacks trace suspended stack roots,
bindings, eval contexts, and watch errors during collection. Saved JIT frame stacks retain their
registrations, so code reclamation also sees suspended fibers.

Root tracing covers all namespaces (including immutable `ns@commit`
namespaces) **and** the values in `GlobalEnv::version_cache`, so versioned
values that exist only in the cache (native HEAD fallbacks) survive
collection.

### `apply_seq` submodule

`apply_to_seq(callee, args, env) -> EvalResult` is `(apply callee a b tail)`,
with `args` = `[a, b, tail]`. The tree walker, the IR interpreter, first-class
`apply` and compiled code (`callback::invoke_apply`) all use it. `tail` may be
infinite:

| Callee | Elements realized (prefix included) |
|---|---|
| Clojure fn or closure, any tier | at most `n + 1`, where `n` is the larger of the variadic arity's required count and the widest fixed arity; the variadic arity receives the seq itself as its rest parameter |
| Keyword, map, set, vector | at most 3 (more than 2 is an arity error) |
| Native fn with `Arity::Fixed(n)` | at most `n + 1` |
| `clojure.core/concat` with a lazy `tail` | 3, then as the result is consumed |
| `clojure.core` `=`, `==`, `<`, `>`, `<=`, `>=` with a lazy `tail` | up to the first adjacent pair that fails |
| Protocol fn | 1 for dispatch, then as for the implementation |
| Multimethod | as for the dispatch fn and then the method |
| Other variadic natives, and variadic `^:async` fns | all (they take a flat argument slice) |

A variadic arity is entered with **packed** arguments `(fixed…, rest)`, through
`GlobalEnv::call_cljrs_fn_packed` (and `tiered::apply::call_cljrs_fn_packed`,
`interp::apply::call_cljrs_fn_packed`, `env::depth::call_cljrs_fn_packed`), or
`NativeFn::shape` for a compiled closure. `recur` into a variadic arity supplies
the same shape, so it does not realize the rest seq either.

### `apply` submodule

`apply_value` applies an evaluated callee to evaluated args (functions,
keywords, maps, sets, vars, protocol/multimethod dispatch). `apply_fn_body(callee,
args, env)` runs a function's body on the current stack without `^:async`
dispatch; the async runtime calls it from the fiber an `^:async` call spawns. For a
`Value::ProtocolFn` callee whose protocol has `extend_via_metadata` set (`(defprotocol
Name :extend-via-metadata true ...)`), dispatch first checks the first arg's
metadata for an entry keyed by the method's FULLY-QUALIFIED SYMBOL — `ns/method`,
built from `Protocol.ns`, which is why `protocol*` has to be a special form —
e.g. `` (with-meta {} {`my-method (fn [this] ...)}) ``, before falling back to
the type-tag `impls` lookup. This lets a value implement a protocol without a
matching `extend-type`/`extend-protocol`. Protocol dispatch helpers shared with the
Phase 10.6 inline caches:

- `type_tag_of(val: &Value) -> Arc<str>` — canonical protocol dispatch tag of a value
- `type_tag_matches(val: &Value, tag: &str) -> bool` — allocation-free equality
  against a cached tag; must agree exactly with `type_tag_of` (used by
  `rt_call_ic`'s hot path in `cljrs-compiler`)
- `dispatch_if_async(callee, args, env)` — spawn `^:async` callees on the async runtime

Multimethod dispatch tries the exact `pr_str(dispatch-val)` key first, then the
generation-tagged method cache, the ad-hoc hierarchy, and finally `:default`.
The cache is tagged with the root-binding generation of
`clojure.core/global-hierarchy` plus the target `MultiFn`'s own method-table
generation. `Var::bind` advances the former after `derive`/`underive` replace
the hierarchy root; `defmethod`, `remove-method`, and `prefer-method` advance
the latter. Mutations in unrelated runtimes or multimethods therefore do not
invalidate this cache.

On a miss, `global_hierarchy_snapshot` reads the hierarchy root and generation
once. `hierarchy_method_key` shares its ancestor table across the complete
candidate scan and recursive vector comparisons; `isa_with_ancestors` is the
non-public comparison helper. The native dispatch seam deliberately reads the
Var root, while the Clojure `isa?` function uses normal symbol resolution.
`global-hierarchy` is private and non-dynamic, so both observe the same value.

Inherited preferences and hierarchy specificity remove dominated candidates.
If several maximal candidates remain, dispatch reports only that sorted
conflicting frontier in a `Multiple methods in multimethod ...` error.

### `callback` submodule

Thread-local eval context for Rust→Clojure callbacks (`invoke`, `with_eval_context`). The context is pushed automatically around native builtin calls and by the Tier-1 IR executor; rt_abi bridges (`rt_call`, `rt_load_global`, the HOF bridges) dispatch through it. Public API includes:

- `push_eval_context(env: &Env)` / `pop_eval_context()` — bracket a native call with the current env's globals + namespace
- `capture_eval_context() -> Option<(Arc<GlobalEnv>, Arc<str>)>` — snapshot the innermost context (e.g. to hand to another thread)
- `install_eval_context(globals, ns)` — push a previously captured context (spawned threads)
- `install_eval_context_guard(globals, ns) -> EvalContextGuard` — like `install_eval_context`, but pops on drop (including unwind); used by the JIT-native dispatch seam
- `current_is_async() -> bool` — whether the innermost context is inside an `^:async` body
- `invoke(f: &Value, args: Vec<Value>) -> ValueResult<Value>` — call a Clojure-callable value through the innermost context. Honors `^:async` dispatch (via `apply::dispatch_if_async`) so a native/compiled caller of an `^:async` fn gets a `Value::Future`, not a synchronously-run body. The result (or thrown value) is re-rooted in the caller's allocation frame (`cljrs_gc::retain_in_alloc_frame`), so native code may buffer results in Rust storage across later callbacks and collections (e.g. `sort-by` keys)
- `invoke_apply(f: &Value, args: Vec<Value>) -> ValueResult<Value>` — `invoke` for `apply`: the last of `args` is the seq of remaining arguments (see `apply_seq`)
- `invoke_owned(f: &Value, args: Vec<Value>) -> ValueResult<Value>` — like `invoke`, but the call runs in its own allocation frame and nothing it allocated stays rooted afterwards; the caller must store the result in rooted storage before its next GC-capable operation. Used by `reduce`'s fold so per-step accumulators are not pinned until the fold returns
- `with_eval_context(f)` — run a closure with a temporary `Env` built from the innermost context
- `eval_error_to_value_error(error: EvalError) -> ValueError` — preserve thrown values and resource errors; confirm memory faults for compiled entry points

### Isolate factory

`IsolateFactory = Arc<dyn Fn() -> Result<Arc<GlobalEnv>, String> + Send + Sync>` builds the runtime of a new isolate.  A `GlobalEnv` holds heap pointers and never crosses threads, so an isolate spawned from Clojure (`spawn-isolate` in `cljrs-async`) gets a runtime of its own; the factory runs on the new isolate's thread, inside its `LocalSet`, and returns a fully initialised environment.

- `GlobalEnv::set_isolate_factory(&self, factory: IsolateFactory)` — install it (the `cljrs` CLI does); replaces any earlier factory
- `GlobalEnv::isolate_factory(&self) -> Option<IsolateFactory>` — `None` means this runtime may not spawn isolates, which keeps a sandboxed guest on one metered isolate

### `async_hook` submodule

The optional async-runtime seam (`AsyncRuntime` trait, installed by `cljrs-async`).  `^:async` bodies are never compiled to state machines: on native targets each call runs its body on a fiber, and on wasm32 through `eval_async` (virtual-threads plan Phase 5; TODO.md Phase H is closed).

---

## Module `builtins`

The `clojure.core`-equivalent runtime implemented in Rust, registered into a
name → fn dispatch table by `builtins::register_all(&globals, ns)`.
`BOOTSTRAP_SOURCE` (`bootstrap.cljrs`) and `CLOJURE_TEST_SOURCE`
(`clojure_test.cljrs`) are the embedded Clojure sources evaluated on top of it.

`builtins::register_clojure_test_natives(globals: &Arc<GlobalEnv>)` interns
`clojure.test/-catch-matches?`, which applies `interp::special::catch_type_matches`
for `thrown?` and `thrown-with-msg?`.  Call it before evaluating either embedded
`clojure.test` source (the builder and `cljrs-stdlib` both do).

```rust
pub const EXPERIMENTAL_NS: &str;                                  // "cljrs.core.experimental"
pub const EXPERIMENTAL_SOURCE: &str;                              // experimental.cljrs
pub fn register_experimental(globals: &Arc<GlobalEnv>, ns: &str); // the future family
```

`register_experimental` adds compatibility names for the core future functions.
`EXPERIMENTAL_SOURCE` adds the compatibility `future` macro.
See [Futures on an isolate](#futures-on-an-isolate).

### Map entries

Map entries are a dedicated type, not plain 2-element vectors: seq'ing a map,
`find`, and the `map-entry` constructor produce vectors tagged as entries
(`PersistentVector::map_entry` in `cljrs-value`).

- `(map-entry k v)` / `(map-entry coll)` — build an entry from a key and
  value, or from any seqable of exactly two elements.
- `(map-entry? x)` — true only for real entries; `(map-entry? [:a 1])` is
  false.
- `key` / `val` (bootstrap) — accept only real map entries and throw
  otherwise.

Entries otherwise behave exactly like 2-element vectors (equality, hashing,
printing, `nth`, destructuring), and, as in Clojure, any vector derived from
an entry (`conj`, `assoc`, `pop`, `subvec`, ...) is a plain vector again.

### Unchecked arithmetic

Includes the `unchecked-*` integer arithmetic family — `unchecked-add`,
`unchecked-subtract`, `unchecked-multiply`, `unchecked-inc`, `unchecked-dec`,
`unchecked-negate` (and their `-int` aliases) — which wrap on overflow, in
contrast to `+`/`-`/`*`, which promote overflowing Long results to BigInt at
every tier.

### Docstrings (`doc` / `doc-data`)

`register_all` attaches `:doc` var metadata to native builtins from the
`BUILTIN_DOCS: &[(&str, &str)]` table (in `builtins.rs`), keyed by the name
the builtin is interned under. Not every builtin has an entry — special-form
stub vars and rarely-used internals are skipped, and a builtin later
redefined in `bootstrap.cljrs` (e.g. `swap!`, `partition`, `range`) carries
its docstring there instead, since the Clojure-level `defn`/`defmacro`
re-interns the var (see the `interp` module below for how `def`/`defn`/
`defmacro` capture docstrings into var meta). Any builtin *may* carry a
docstring simply by adding a `BUILTIN_DOCS` entry; `#[cfg(test)] mod
doc_tests` in `builtins.rs` asserts every entry names something actually
registered, and that there are no duplicate names.

`doc-data` (`builtin_doc_data`, registered as a native fn) takes a `Var`
(`#'foo`), a value carrying attached metadata (`with-meta`), or a bare
function value, and returns `{:doc <string-or-nil> :arities <vector-or-nil>}`.
`:arities` prefers `:arglists` var metadata when present (real parameter
names, from `def`/`defn`/`defmacro`); otherwise it synthesizes placeholder
parameter names (`arg1`, `arg2`, ...) from a native fn's `Arity` shape, since
native fns don't carry real parameter names.

`clojure.core/doc` (a macro, defined in `bootstrap.cljrs`) wraps `(var sym)` +
`doc-data` in a `try`/`catch` so `(doc some-unbound-symbol)` returns `nil`
instead of throwing, and returns just the `:doc` string.

### Reader-conditional resolution (`form.rs`)

The reader is platform-agnostic: it parses every branch of `#?(...)` / `#?@(...)`
and hands back a `FormKind::ReaderCond` node. Selecting the platform branch is
therefore the job of each form-consuming boundary, and this module holds the
calculations they share. This runtime answers to two feature keys: `:cljrs`, the canonical
key (the dialect's own name, which portable libraries such as malli use), and
`:rust`, a legacy alias that selects the same branch.
Clauses are tried in source order and the first match wins, as in Clojure;
`:default` always matches, so `#?(:default :a :cljrs :b)` selects `:a`.
The tree-walk evaluator, quoted data, syntax-quote, `ns` require specs, catch
targets and AOT all go through `select_reader_cond`.

```rust
/// Whether `k` (a keyword name, no colon) is a feature key of this runtime:
/// `"cljrs"` (canonical) or `"rust"` (legacy alias).
pub fn is_platform_feature(k: &str) -> bool;

/// The first clause whose key is a platform feature or `:default`, in
/// clause order; `None` when no clause matches.
pub fn select_reader_cond(clauses: &[Form]) -> Option<&Form>;

/// Expand `#?`/`#?@` across a sibling slice: a non-splicing conditional
/// becomes its selected branch (or is dropped), a splicing one contributes
/// that branch's elements inline.
pub fn expand_reader_conds(forms: &[Form]) -> Vec<Form>;

/// As above, borrowing the input unchanged when it holds no conditional.
pub fn expand_reader_conds_cow(forms: &[Form]) -> Cow<'_, [Form]>;

/// A slice that gets chunked by two was left with an odd number of forms.
pub struct OddArity(pub usize);

/// Expand, then require even length. Used by every construct that chunks
/// siblings into pairs - map literals and `let*`/`loop*`/`binding` vectors,
/// in both evaluators - since a splice's contribution is branch-dependent
/// and the written parity does not decide the expanded parity.
pub fn expand_pairs(forms: &[Form]) -> Result<Cow<'_, [Form]>, OddArity>;

/// Convert a form to the value it denotes, without evaluating. Resolves
/// conditionals in every container arm. Errors on a map whose expansion has
/// odd length, and on a `#?@` with no sibling sequence to splice into.
pub fn form_to_value(form: &Form) -> EvalResult<Value>;
```

Callers phrase `OddArity` in their own words (`map literal must have an even
number of forms`, `let* binding vector must have even length`, ...), so the
parity rule lives here while the message stays at the boundary.

### Reader metadata on values

`form_to_value` attaches a `^meta` annotation to the value it denotes, so
`(meta '^{:x 1} [1])` answers `{:x 1}` as on the JVM. Shorthands expand as the
reader does, stacked annotations merge with the outer one winning, and values
that cannot carry metadata (the JVM's `IObj`) drop it rather than growing a
wrapper. A nil annotation carries nothing, and `(with-meta x nil)` clears
metadata instead of storing a nil-meta wrapper.

An annotation appears in two positions, and they differ in exactly one thing:
inside `quote` it is data (`'^{:x (+ 1 2)} [1]` keeps the unevaluated list),
outside it is evaluated (`^{:x (+ 1 2)} [1]` carries `{:x 3}`). Both go through
`expand_meta_annotation`, parameterised on that one difference, so the two
shorthand tables cannot drift apart.

*Which* forms take an evaluated annotation as runtime metadata is
`Form::takes_runtime_meta` in `cljrs-reader` — shared with IR lowering so a
promoted or AOT-compiled body answers `meta` the same way an interpreted one
does.

```rust
/// Values that can carry metadata (the JVM's `IObj`).
pub fn supports_meta(value: &Value) -> bool;

/// The map a `^meta` annotation denotes, expanding the reader shorthands
/// (`^:kw` → `{:kw true}`, `^Sym` → `{:tag Sym}`, `^"Str"` → `{:tag "Str"}`).
/// `general` resolves the non-shorthand case — `form_to_value` inside `quote`,
/// evaluation outside it. Errors on an annotation that denotes a non-map.
pub fn expand_meta_annotation(
    meta: &Form,
    general: &mut dyn FnMut(&Form) -> EvalResult<Value>,
) -> EvalResult<Value>;

/// Assoc every entry of `overlay` onto `base`; the outer annotation wins a clash.
pub fn merge_meta_values(base: &Value, overlay: &Value) -> Value;

/// Attach an expanded annotation to the value it annotates, merging with any
/// metadata already present and dropping it for a value that cannot carry one.
pub fn attach_meta(value: Value, annotation: Value) -> Value;
```

`interp::special::compile_meta_form(meta: &Form, env: &mut Env) ->
EvalResult<Value>` is the evaluated-position wrapper over
`expand_meta_annotation`; `def` uses it for a `^meta` on the name.

Metadata is *transparent* to type dispatch and to every `clojure.core`
predicate: `type_tag_of` and `type_tag_matches` both unwrap (they must agree, or
an annotated dispatch value is a permanent inline-cache miss), and
`tests/meta_predicate_gate.rs` drives `ns-publics` rather than a hand-written
list so a predicate added later is checked without being remembered.

### Phase B3 — `shared-atom` (cross-isolate, two-tier atom ADR)

`shared-atom` is the cross-isolate tier of the two-tier atom design in
`docs/async-worker-pool-plan.md`.  Unlike `atom` (isolate-local, GC-backed),
its contents are promoted to a `Send + Sync` `SharedValue`
(`cljrs_value::shared`) behind a lock-free `ArcSwap`, so the reference can cross
the isolate boundary and be mutated concurrently:

- `(shared-atom x)` — construct, promoting `x` (non-promotable values such as
  closures and native resources are rejected here).
- `(shared-atom? x)` — predicate.
- `deref` / `reset!` / `swap!` / `compare-and-set!` — dispatch on
  `Value::SharedAtom` alongside the local `atom` path; writes promote, reads
  demote, and `swap!`/`compare-and-set!` use a single lock-free CAS with retry.

---

### Ad-hoc hierarchies

`derive`, `underive`, `isa?`, `parents`, `ancestors` and `descendants` are
defined in `bootstrap.cljrs`, not registered as native builtins: a hierarchy is
a plain `{:parents {} :descendants {} :ancestors {}}` value and every operation
on it is pure data manipulation. The 3-arity forms are pure functions of that
value; the 2-arity forms read and `alter-var-root`
`clojure.core/global-hierarchy`. `make-hierarchy` stays native
(`builtin_make_hierarchy`). Multimethod dispatch consults the same var — see
`env::apply::global_hierarchy_snapshot`. Every `Var::bind` advances that Var's
root-binding generation, which makes `derive`/`underive` cache invalidation an
ordinary consequence of replacing the hierarchy root. The hierarchy value and
its private helper functions carry `:private true`, so core refers do not
expose them in application namespaces.

### Host clock (`time.rs`)

- `(nanotime)` — nanoseconds since the Unix epoch (wall clock).
- `(System/currentTimeMillis)` — milliseconds since the Unix epoch.
- `(System/nanoTime)` — nanoseconds from a fixed origin taken at startup on
  native targets (`init_clock`, called from `register_all`). The eager
  initialization is skipped on `wasm32-unknown-unknown`, where
  `Instant::now()` is unavailable. Monotonic and unaffected by wall-clock
  adjustments, so only differences are meaningful.
- `(Thread/sleep ms)` — blocks the current thread, same as `(sleep ms)`.

The `System/…` and `Thread/…` names follow the existing `Math/…` convention: a
JVM static's name registered as an ordinary builtin, so portable code that
reaches for a clock resolves without a reader conditional.

### Process environment (`builtins.rs`)

- `(System/getenv)` — the whole environment, as a map of string to string.
- `(System/getenv "NAME")` — that variable's value, or `nil` when unset.

Same convention as the clock above, and the same nil-for-unset answer as
`java.lang.System/getenv`, so `.cljc` that reads an environment variable needs
no reader conditional.

Reads through `std::env::vars_os` and skips what is not valid UTF-8:
`std::env::vars()` *panics* on a non-UTF-8 entry, and one stray variable in the
caller's environment must not take the runtime down. The one-arg form reports
such a variable as unset, which is `std::env::var`'s own answer rather than a
guess at an encoding.

`System/getenv` is **denied inside a transaction function** (`env::policy`):
the environment is process-global state the transaction was not handed as an
argument, and it can change under it between retries.

### `eval`

`eval` is registered as a sentinel and intercepted where the environment is
available (`interp::apply::eval_call`, and by name in the IR interpreter and
the async tree-walker). It converts the form *value* back into a `Form`
(`interp::macros::value_to_form`) and evaluates it in a fresh top-level
environment of the current namespace, so it sees vars but not the caller's
locals.

### Futures on an isolate

`clojure.core` provides `future`, `future-call`, `future?`, `future-done?`,
`future-cancelled?`, and `future-cancel`. The experimental namespace retains
these names for compatibility.

```clojure
(def ^:dynamic *request* nil)
(binding [*request* :example]
  @(future [*request* @(future 42)]))
;; => [:example 42]
```

The installed `AsyncRuntime::spawn_fiber_call` hook runs ordinary functions on
native fibers. Each child receives the caller's dynamic bindings, active gas
meters, and interrupt flags. The bindings remain private to that child.
Future dereference parks the calling fiber, including through ordinary functions.
The CLI and AOT entry points provide root fibers for top-level evaluation.

Fibers share one isolate thread. Isolates provide parallel Clojure execution.
`future-cancel` cancels the result without interrupting the body. Dereferencing
a cancelled future raises `future was cancelled`. Cancellation remains sticky
after the body returns.

On wasm32, the hook retains LocalSet tasks and the async waiting rules.
Without an installed async runtime, `future-call` returns an error.

### Chunked seqs (`builtins::chunk`)

`(seq v)` on a vector and integer `range` produce seqs chunked in runs of
`CHUNK_SIZE` (32), built one chunk at a time. `map` (one collection), `filter`,
`remove`, `keep`, `map-indexed`, `keep-indexed`, `concat`, `mapcat` (one
collection) and `for` preserve chunks, so their functions run a chunk ahead of
the consumer, as on the JVM. `(range)` and lists are not chunked.

```rust
pub const CHUNK_SIZE: usize;
pub fn vector_seq(vector: &GcPtr<PersistentVector>) -> Value; // nil when empty
```

`clojure.core` has `chunked-seq?`, `chunk-first`, `chunk-rest`, `chunk-next`,
`chunk-cons`, `chunk-buffer`, `chunk-append` and `chunk`. A chunk is a vector;
a chunk buffer is a transient vector. The seq itself is a
`Value::ChunkedCons` over a shared array, which the native steps behind `map`,
`filter` and `keep` read and write directly.

## Module `interp`

Self-contained tree-walking interpreter for Clojure.

**Phase:** Core interpreter — implemented.  `no-gc` region/static-sink support (Phases 4–5), blacklist integration (Phase 6), and integration tests (Phase 8) of `docs/archive/no-gc-plan.md` — implemented.

Evaluates Clojure `Form` ASTs produced by `cljrs-reader`, managing lexical
environments, special forms, function application, and the recur trampoline.

Allocations are scoped per function call and per loop iteration: under GC, each
trampoline iteration (`call_cljrs_fn`, `eval_loop`) runs inside its own
`cljrs_gc::push_alloc_frame()`, so that iteration's intermediates — and a
`recur`'s now-dead values — become collectable when the frame drops, instead of
being pinned in `ALLOC_ROOTS` for the lifetime of the enclosing top-level form.
The return value / recur args are moved out before the frame drops and re-rooted
at the next iteration (or by the caller on return); no GC safepoint runs in the
interval (GC fires only at explicit safepoints, with a one-cycle grace period —
see `cljrs-gc`). Under the `no-gc` Cargo feature the same scoping is achieved
with the allocation-context stack protocol (scratch regions for function/loop
scopes; `StaticArena` for static-sink expressions).
When the `env` module's transaction policy and `InvocationGuard` are active, the
same tree walker denies external capabilities and routes all allocations into
one invocation-lifetime region instead.

### `eval(form, env) -> EvalResult`

Evaluate a single `Form` in `env`.  Entry point for the interpreter.

### `eval_with_gas(form, env, credits) -> EvalResult`

Evaluate a form with a cooperative execution-credit budget. Tree-walker form
entries cost one credit; Tier-1 IR and JIT basic blocks use the same weighted
`phis + instructions + terminator` approximation. Exhaustion returns
`EvalError::GasExhausted`; ordinary `eval` calls remain unmetered.

This is a cooperative mechanism and currently a host API rather than a CLI or
nREPL policy. Native builtins that do substantial work without re-entering the
evaluator may consume fewer credits than equivalent interpreted code. Compiled
code emits a checkpoint call at every basic block even when no meter is active;
avoiding that always-on JIT cost requires a future metering-mode fast path.

### `eval_call(site, func_form, arg_forms, env) -> EvalResult`

Evaluate a function-call form.  Handles macros, native-function special cases,
and user-defined `CljxFn` application with the recur trampoline.  `site` is the
whole call `Form` when it is a stable AST node; a macro call's expansion is
memoized on it (`cljrs_reader::ExpansionCache`), keyed by macro identity and
current namespace, so re-evaluating the site does not re-run the macro.
While a macro function runs, `*ns*` is the namespace of the code being
expanded, not that of whoever called the enclosing function, so `resolve` in a
macro sees the aliases and refers of the call site.

### `eval_body(forms, env) -> EvalResult`

Evaluate a sequence of forms, returning the value of the last one.

### `call_cljrs_fn(f, args, env)` / `call_cljrs_fn_owned(f, args: Vec<Value>, env)`

Tree-walk a function call with the recur trampoline. The owned form takes the
argument vector; once parameters are bound (under GC) it overwrites the vector's
slots with `nil`, because the environment now owns them, so a consumed
lazy-sequence head replaced by `recur` is collectable (#538). The borrowed form
copies the caller's slice. A variadic `recur` keeps its replacement values rooted
while the rest collection is spread. When the body's final form is a direct
`(loop [...] ...)`/`loop*`, the parameters it shadows with simple binding names are
set to `nil` in the parameter frame once its initializers have run
(`special::eval_fn_tail`): they are hidden for the rest of the call. Loops under
`if`/`let`/`try`/macros, destructured loop bindings, and parameters a closure
captured keep their references.

### `eval_loop(args, env) -> EvalResult`

Evaluate a `loop*` form.  Initial entry binds like `let`: each initializer is
evaluated with the patterns before it already bound (in a temporary frame), so
`(let [a 40] (loop [a 2 b (inc a)] …))` binds `b` to `3`.  `recur` evaluates
all its arguments against the current iteration, then rebinds every pattern
together in the next iteration's frame.  Each iteration is scoped in its own allocation frame
so intermediate allocations are freed per iteration: under GC a
`cljrs_gc::push_alloc_frame()` that drops at the end of the iteration; under
`no-gc` a `ScratchGuard` popped before the tail expression (recur args or return
value).

### `eval_defn(args, env) -> EvalResult`

Evaluate a `defn` form.  Accepts metadata on the name (`(defn ^:async f …)`),
an attr-map (`(defn f {:async true} …)`), or the params vector
(`(defn f ^:async [..] …)`, detected by `eval_fn`); `^:async` marks the resulting `CljxFn`
as async.  Under `no-gc`, wraps fn creation in `StaticCtxGuard` so the `CljxFn`
object lands in the `StaticArena`.

### Docstring / `:arglists` metadata (`def`, `defn`, `defmacro`)

`eval_def`, `eval_defn`, and `eval_defmacro` all recognize an optional
docstring positional arg (`(def name "doc" val)`, `(defn name "doc" [..] ..)`,
`(defmacro name "doc" [..] ..)`) and store it as `{:doc "..."}` in the
resulting Var's metadata, merged with any reader/attr-map metadata via
`merge_meta`.  `defn`/`defmacro` additionally derive `{:arglists (...)}` from
the evaluated `CljxFn`'s parsed arities (`arglists_meta`, in `special.rs`);
for `defmacro` the implicit `&form`/`&env` params are elided from the shown
signature.  This is what `clojure.core/doc` and `doc-data` (in the `builtins`
module) read back, and what `cljrs-nrepl`'s `op_lookup` surfaces to editors.

### Recognising `:async`

`fn`/`defn` set `CljxFn::is_async` when a `^meta` form (or attr-map literal)
requests `:async`, as decided by `Form::requests_async` in `cljrs-reader` — the
same predicate IR lowering uses.  `env::apply::dispatch_if_async` checks the
flag at call time to route through the async runtime.  The `^:async` may sit on
the fn's first argument (`(fn ^:async [..] ..)`, peeled by `eval_fn`), on the
params vector after a name (`(fn name ^:async [..] ..)`; both per
`Form::fn_args_request_async`, which `eval_fn` and IR lowering share), or on the
whole form (`^:async (fn [..] ..)`, handled by `eval`'s `FormKind::Meta` arm,
which also attaches `{:async true}` as metadata since an `fn` form takes runtime
metadata).  IR lowering refuses any body containing such an anonymous async fn
(`Form::is_async_fn_form`), so it is always built here and calling it returns a
`Future` in every tier.

The spellings that request async, exhaustively (`^{:async true}` works wherever
`^:async` does, and `fn*` wherever `fn` does):

| spelling | async? |
|---|---|
| `^:async (fn [..] ..)` | yes |
| `(fn ^:async [..] ..)` | yes |
| `(fn ^:async name [..] ..)` | yes |
| `(defn ^:async name [..] ..)` | yes |
| `(defn name {:async true} [..] ..)` | yes |
| `(fn name ^:async [..] ..)` | yes |
| `(defn name ^:async [..] ..)` | yes (also after a docstring / attr-map) |
| `(fn name (^:async [..] ..))` | **no** — metadata on a multi-arity clause's params is a hint |

### Which natives need form-level interception

`is_form_intercepted(name) -> bool` is the canonical list of natives that
`eval_call` intercepts because they need unevaluated forms or the environment.
The async tree-walker (`cljrs-async`) and the IR interpreter consult it instead
of keeping their own copies; the `match` in `eval_call` must have an arm for
every name it reports.

### Special handlers in `apply.rs`

Each handler evaluates its key expressions under the correct allocation context:

| Handler | Static-sink guard coverage |
|---|---|
| `handle_atom_call` | initial value |
| `handle_reset_bang` | new value |
| `handle_swap_call` | function return value |
| `handle_volatile` | initial value |
| `handle_vreset` | new value |
| `handle_vswap` | function return value |
| `handle_agent_call` | initial value |
| `handle_alter_var_root` | function return value |
| `handle_intern` | value expression (3-arg form) |

### Parameter binding: `bind_fn_params` vs `bind_fn_params_positional`

```rust
pub fn bind_fn_params(arity: &CljxFnArity, args: &[Value], env: &mut Env) -> EvalResult<()>;
pub fn bind_fn_params_positional(arity: &CljxFnArity, args: &[Value], env: &mut Env) -> EvalResult<()>;
/// `bind_fn_params` for `args` already shaped `(fixed…, rest)` when `packed`.
pub fn bind_fn_params_packed(arity: &CljxFnArity, args: &[Value], packed: bool, env: &mut Env) -> EvalResult<()>;
```

Sequential destructuring of a seq (`Cons`, chunked or lazy) takes only the
positions the pattern names, and `&` binds the seq that remains, so it works on
infinite input.

Both bind an arity's positional params and its rest list into the current frame.
`bind_fn_params` additionally expands the arity's destructuring patterns, and is
what the tree-walker (and `cljrs-async`) calls.  `bind_fn_params_positional`
stops short of that, and is what `tiered::apply::execute_ir` calls: the lowered
prologue already binds the destructured names as IR registers, and the ANF
lowerer never emits `LoadLocal`, so the env copy is never read.  Producing it
anyway would evaluate each `:or` default twice per call — destructuring defaults
are eager, so a side-effecting one would fire once here and once in the prologue
(issue #363).

`interp::destructure::value_to_seq_vec(&Value) -> ValueResult<Vec<Value>>`
converts a seqable value to its elements. It roots the source during realization
and propagates lazy thunk errors, including rejected carrier waits on parked fibers.
Strings, queues and arrays are walked too. Records and non-seqable values return
an empty vector. Destructuring and sequence consumers propagate these errors to
their evaluator.

Map destructuring looks each key up with `get`, so it also reads records, vectors
and sets.

`builtins::builtins::numeric_as_f64(&Value) -> ValueResult<f64>` converts any
number to a double, and is an error for every other value. `clojure.math` in
`cljrs-stdlib` reads its arguments with it.

`builtins::builtins::value_to_seq(&Value) -> ValueResult<Vec<Value>>` is the
strict form `apply` uses in every tier: it walks strings, arrays and records
too, and rejects non-seqable values.

### Value-level special form helpers (IR interpreter API)

The IR interpreter receives already-evaluated `Vec<Value>` arguments rather than
`&[Form]` AST nodes.  These public functions mirror the `handle_*` form-level
handlers but accept pre-evaluated args, allowing the IR interpreter to
implement sentinel operations without hitting the stub errors registered in
`clojure.core`:

| Function | Operation |
|---|---|
| `eval_atom(args, env)` | `atom` — create an atom, honoring `:meta` / `:validator` options (also used by `apply_value` when `atom` is called as a value with options) |
| `eval_reset_bang(args, env)` | `reset!` — validate, store, fire watches |
| `eval_swap_bang(args, env)` | `swap!` — apply f to atom, store result |
| `eval_compare_and_set_bang(args, env)` | `compare-and-set!` — validate the candidate, CAS against the snapshot *identical* to `expected` (equal-but-distinct values do not match), fire watches only on success. `apply_value` routes `reset!` / `swap!` / `compare-and-set!` native calls here so no dispatch path bypasses the validator/watch contract |
| `eval_volatile(args)` | `volatile!` — create a new volatile |
| `eval_vreset_bang(args)` | `vreset!` — reset volatile value |
| `eval_vswap_bang(args, env)` | `vswap!` — apply f to volatile value, store result |
| `make_delay_from_fn(f, globals, ns)` | `make-delay` — wrap zero-arg fn in a `Delay` |
| `eval_alter_var_root(args, env)` | `alter-var-root` — apply f to var root, store result |
| `eval_vary_meta(args, env)` | `vary-meta` — apply f to obj metadata |
| `eval_eval(args, env)` | `eval` — convert a form value back to a `Form` and evaluate it at top level of the current namespace (vars visible, caller's locals not) |
| `eval_with_bindings_star(args, env)` | `with-bindings*` — push binding frame, call f |
| `eval_send_to_agent(args, env)` | `send` / `send-off` — dispatch action to agent |
| `dispatch_method(method, target, args)` | `(.method target args…)` — interop method dispatch on an evaluated target (strings, vectors, seqs); on a `TypeInstance` only `.-field` reads are supported (mutable cell first, then the field map) |
| `is_method_sugar(head)` | re-exported from `cljrs_ir::lower`: whether a head symbol is the `.method` / `.-field` sugar (`..` and a bare `.` are not). One definition, read by `eval_call`, `cljrs-async`'s `eval_call_async`, the ANF lowerer and the AOT driver |

`make_lazy_seq_from_fn(f, globals, ns)` (already public) creates a `LazySeq`
from a zero-arg callable; the above `make_delay_from_fn` is the analogous
helper for `Delay`.

### `special.rs` notes

`eval_special_at_site(site, head, args, env)` is the crate-private dispatch
used by the tree-walker when an immutable source form is available. Function
literals prepare their desugared bodies once in the source site's cache;
instances share those `Arc<[Form]>` bodies while retaining fresh captures and
arity ids. Only the first instance from a site is GC-charged for the shared
body (`CljxFnArity::charge_body`). Parameter auto-keywords are still resolved per evaluation. The
public `eval_special` and synthesized `defn`/`letfn` paths keep the uncached
fallback, and temporary reader-conditional expansions do not populate a site.

`parse_arity` peels primitive type hints (`^long x`, `^doubles a`) off params
into `CljxFnArity::param_hints`; `let*`/`loop*` binding hints are stripped via
`bind_pattern`'s `Meta` arm (`destructure.rs`); `desugar_pre_post_conditions`
rewrites `{:pre [...] :post [...]}` maps into assertion forms (binding `%` to
the return value in `:post` conditions); `spec_element` resolves a reader
conditional in ANY slot of an `ns` require spec, namespace included, so
`[#?(:clj clojure.core :cljs cljs.core) :as core]` reads — an option selecting
no branch is dropped, a namespace selecting none is an error.

**Pieces shared with the async evaluator.** `cljrs-async`'s `eval_async` (wasm32 only; native
targets run `^:async` bodies on fibers with this evaluator) has its
own arm for every special form that evaluates a sub-expression in place, because
running one on the sync path parks the `LocalSet` thread at any `await` inside
it. To keep those arms from re-implementing the forms, `special.rs` exposes each
form's non-evaluating parts:

| item | used for |
|---|---|
| `parse_try_args`, `CatchClause`, `catch_type_matches`, `eval_error_to_value` | `try` |
| `DefTarget`, `parse_def(args, env) -> EvalResult<DefTarget>`, `intern_def(target, val, env)` | `def`: name, merged `^meta`/docstring and value form, then interning an evaluated value |
| `defonce_existing(name, env) -> Option<Value>` | `defonce`: the already-bound var it leaves untouched |
| `throw_value(val) -> EvalError` | `throw`: wraps a non-error value in an `ExceptionInfo` |
| `set_bang_symbol(sym, val, env)`, `set_bang_field_target(form) -> Option<(&str, &Form)>`, `set_type_instance_field(inst, field, val)`, `set_bang_target_error()` | `set!` on a symbol, on `(.-field inst)`, and the error for any other target |
| `push_letfn_frame(args, env) -> EvalResult<()>` | `letfn`: pushes a frame with every fn mutually bound (popped already on error) |

Two thread-local stacks gained a resume operation for the same caller, which
keeps `binding`/`with-out-str` state installed only while its own task is
polled: `dynamics::take_frame(guard) -> HashMap<VarKey, Value>` pops a
`binding` frame and returns it, and
`builtins::builtins::suspend_output_capture() -> Option<SuspendedOutputCapture>`
takes the top capture entry off the stack without draining it
(`SuspendedOutputCapture::resume(&self)` pushes it back,
`SuspendedOutputCapture::finish(self) -> String` takes the captured text).

Capture-stack entries are shared handles, so output capture follows spawned
fibers the way the JVM conveys `*out*`:
`builtins::builtins::convey_output_capture() -> ConveyedOutputCapture`
snapshots the stack and `ConveyedOutputCapture::install(self)` installs it in
the child (cljrs-async's `conveyed_fiber` does both). Text a `future`,
`thread` or `go` body prints therefore lands in the enclosing `with-out-str`
buffer or nREPL streaming sink; a streaming sink stays live after
`pop_output_capture` for fibers that still hold it.

**The datatype, protocol and multimethod family is Clojure, not Rust.**
`deftype`, `defrecord`, `reify`, `defprotocol`, `extend-type`,
`extend-protocol`, `defmulti` and `defmethod` are all macros in
`bootstrap.cljrs`. What stays here is only what needs the interpreter, and only
two of the seven primitives actually do:

| primitive | kind | why it is irreducible |
|---|---|---|
| `deftype*` | special form | mints a type tag and registers method impls with the fields in scope; returns the tag. With `:reify` in place of the fields, returns an instance that carries its own methods |
| `protocol*` | special form | mints a `Protocol` in the CURRENT namespace — `Protocol.ns` qualifies the method symbol that extend-via-metadata dispatch looks up |
| `protocol-fn` | builtin fn | the dispatch `ProtocolFn` for one method, arity read back out of the protocol's own spec |
| `extend` | builtin fn | writes `{method → fn}` into `Protocol.impls` under a type tag; Clojure's own signature |
| `make-type-instance`, `make-type-instance-mut` | builtin fns | construct a `TypeInstance` (the latter with interior-mutable cells) |
| `multi-fn` | builtin fn | mints a `MultiFn` with an optional default dispatch value |
| `add-method` | builtin fn | writes one entry into `MultiFn.methods`, keyed exactly as `remove-method` reads it |

The one place the family is NOT spelled through its macros is the bootstrap's
own use of it: the three core protocols (`ICounted`, `ILookup`, `ISeqable`)
and their extensions over the collection types are written over `protocol*`,
`protocol-fn` and `extend` directly. The tree-walker re-expands a macro on
every use, and these macros expand with interpreted `map`/`zipmap`, so spelled
as macros those five forms cost ~87ms of every runtime's startup (0.04s became
0.25s, and every test building a runtime per case slowed 8x, measured
2026-09-10). Each is exactly what its macro would produce, and the comment
above them in `bootstrap.cljrs` says so; keep them in step if the macros change
shape.

Because the family is now macro-backed, the two passes that must route it away
from compiled code — `cljrs-ir`'s ANF lowerer and `cljrs-compiler`'s
interpreted preamble — read it on the EXPANDED form. Membership is therefore
stated once, in `cljrs_ir::lower::DISPATCH_FAMILY`, and holds both the surface
names and the `*` primitives they expand to. `builtins.rs` no longer registers
`deftype`, `defrecord` or `reify` as `builtin_stub_nil`: the bootstrap
`defmacro`s bind those vars, so `(resolve 'deftype)` finds a macro. The stubs
that remain are for special forms with no Clojure definition.

Naming the target by SYMBOL in a macro expansion rather than by string in a Rust
handler is not only shorter: `(defmethod other.ns/m ...)` and
`(extend-type T other.ns/P ...)` resolve through the ordinary rules, aliases
included, where a handler doing `lookup_in_ns(current_ns, "other.ns/m")` cannot.

A record or deftype's dispatch tag is qualified by its defining namespace
(`my.ns.Point`), so `extend-type` and `extend-protocol` reach it through the
type's var. An unqualified `Point` therefore has to resolve where it is
extended: defined there, referred, or imported. `ns` honours `(:import [my.ns
Point])`, `(:import (my.ns Point))` and `(:import my.ns.Point)` by referring the
var of each named type that is loaded (`import_types` in `special.rs`; the
package is also tried with `_` read as `-`), and ignores names that are not
loaded types, such as host classes in a `.cljc` file. A type symbol that does
not resolve cannot be told from a native type's tag (`String`, a
`NativeObject`'s `type_tag`), so it registers under the bare name; when a call
then finds no implementation for `my.ns.Point` while one sits under bare
`Point`, the "No implementation" error says so (`unqualified_impl_hint` in
`env/apply.rs`).

Putting the target in evaluation position does cost one thing, and `defmethod`
pays it back deliberately. The two ways a target can be wrong — no such var, and
the wrong kind of var — fail at two different sites once the name is evaluated,
and neither site knows it was serving a `defmethod`. So the missing-var case is
diagnosed in the macro, where the target is still a symbol: `(nil? (resolve
mname))` reports "not defined; require the namespace that defines it". The
wrong-kind case can only be seen after evaluation, so `add-method` states what
the value is *not* ("not a multimethod, got long") rather than naming a target
it was never given. The two messages point at different repairs — a missing
`:require` versus a name that is a `def` — which is what
`defmethod_cross_ns.rs` pins. `resolve` reports a private var just as the JVM
does, so extending one across namespaces still fails on the access rule and is
not mistaken for a missing var.

`deftype*` uses `parse_field_specs` (field name + mutability,
metadata-transparent) and `register_impls_for_tag`. `synth_field_scope` wraps a
method body in a `let*` binding each field a param does not shadow — a mutable
field through `(.-field this)` (the live cell) and an immutable one through
`(:field this)` — plus a hidden `__deftype_self__` handle when any field is
mutable, which is how `eval_set_bang` finds the instance whose cell a bare
`(set! field v)` updates. `resolve_protocol_sym` resolves a protocol named in an
impl position (`deftype*`, and so `reify`/`defrecord`/`deftype`) through the
current ns's `:require :as` aliases and through its own namespace when
qualified — not as a literal intern of the current ns.

An impl fn is anonymous (`MethodImpl::build_fn` in `method_impl.rs`): a method
name does not bind itself in its own body, so a method that calls its own name
dispatches through the protocol, as the impls written by `extend-type` and
`extend-protocol` do. A method name repeated in one form adds an arity to the
same impl fn (`MethodImpl`); two bodies with the same arity are an error. The
fn carries the method name as its `CljxFn::label`, so an arity error still
names the method.

A `:pre`/`:post` map in an impl is expanded before the field scope wraps the
body, so the conditions are checked and can read the fields.

A param shadows a field of the same name wherever its binding form binds that
name (`method_impl::binds`), so `[_ {:keys [x]}]` hides the field `x`. When a
later param reuses the name of the instance param, as in `[_ _]`, the instance
param gets a hidden name, and the fields still read from it.

### `use`

`(ns … (:use …))` and the `clojure.core/use` native both parse each spec with
`interp::special::parse_use_spec_form(form) -> Result<Vec<RequireSpec>, String>`
(lib symbols, `[lib :only … :exclude … :rename {…} :as …]`, prefix lists; the
`:reload`/`:reload-all`/`:verbose` flags are ignored) and load it with the
ordinary `load_ns`, as `RequireRefer::Use(UseFilter { only, exclude, rename })`.
`use` is a function, not a special form, so a user `use` shadows it; the
transaction policy denies it, as it does `require`.

### Qualified special forms (`core/let`)

`interp::macros::qualified_special_form(head, env) -> Option<&str>` gives the
special form a head like `core/let` or `clojure.core/fn` names, when its
namespace part resolves to `clojure.core`. The tree-walker, the capture scan and
AOT's choice of forms to interpret at startup call it directly; the async
evaluator, IR and AOT lowering get the plain name through macroexpansion.

Macroexpansion looks the bare name of a special form up in `clojure.core` only.
A macro called `let` that a namespace defines is called through an alias
(`gen/let`); its bare name means the special form in every tier. Only syntax
quote resolves it (`` `let `` is `gen/let` in that namespace), so the macro can
expand into itself.

### Locals hide macros

`fn`, `let`, `loop`, `and`, `defn` and more are special forms here, and macros
in Clojure. A local of that name hides them as it hides any macro, so
`(let [{:keys [fn]} m] (fn 1))` calls the local. The special symbols of Clojure
(`builtins::special::CLOJURE_SPECIAL_SYMBOLS`, such as `if` and `def`) are
never hidden.

- The tree-walker has the locals in the frames of the `Env`:
  `eval::hidden_by_local(name, env)`.
- Macroexpansion of a whole body runs before the locals exist. `macros::Locals`
  follows the binding forms while it walks: `fn`, `defn`, `let`, `loop`,
  `letfn`, `catch`, and destructuring through
  `destructure::bind_names(pattern, names)`. `Locals::in_frames()` starts with
  the frames of the `Env`.
- The lowerer takes a bare `fn` for the special form, so expansion writes the
  call of a local `fn` as `((do fn) …)`. `macros::hidden_callee(head)`
  recognises that head for the async evaluator.

Code that a macro writes must therefore not use a bare core name. The core
macros quote `clojure.core/let` and so on. Syntax quote qualifies every name
except Clojure's special symbols, interop and class names; it reads `@x` as `(clojure.core/deref x)` and `#'x` as `(var x)`,
so that `x#` in them is a gensym too.

### Constructor syntax (`new`, `Name.`)

`deftype*` records each type's constructor fields in `GlobalEnv`
(`register_type_fields(tag, TypeFields)` / `type_fields(tag)`, where
`TypeFields = Arc<[(Arc<str>, bool)]>` of name and mutability). `new`
(`builtins/new.rs`) builds the instance from them, so it does not go through the
user-visible `->Name` var; a wrong field count is an `ArityError`.

`interp::macros::rewrite_constructor(head, args, env, locals,
known_type_only)` is the single rewrite every tier uses: `(Name. args…)` →
`(clojure.core/new Name args…)` unless `Name.` is a local or var, and a
class-style `my.ns.Name` → `my.ns/Name`. `eval_call` and the async evaluator
call it directly; IR and AOT reach it through macroexpansion (so the nREPL
macroexpand ops show the `new` form too).
`macroexpand_all_with_bound(form, env, bound)` is `macroexpand_all` for a
function body: `bound` has the locals it starts with, and the frames of `env`,
which are those of a caller, do not count.

---

## Module `tiered`

IR-accelerated evaluation. Wraps the tree-walking interpreter in `interp` with
IR lowering and interpretation for faster function execution.

**Phase:** IR tier-1 interpreter — implemented.

When a Clojure function has been lowered to IR — by the warm-threshold
background lowering worker (Phase 10.7, the default), eagerly at definition
time via the `on_fn_defined` hook (`CLJRS_EAGER_LOWER=1`), or from a pre-built
cache — calls are dispatched to the tier-1 IR interpreter. Otherwise they fall
back to the tree-walking interpreter.

Lowering itself is pure Rust (`cljrs_ir::lower`); the `lower` submodule here
orchestrates macro expansion (interpreter) and the Env-free lowering half.

### Public API

```rust
/// Re-exports from the interp and env modules:
pub use crate::env::env::{Env, GlobalEnv};
pub use crate::env::error::{EvalError, EvalResult};
pub use crate::interp::eval::{eval, eval_with_gas};
pub use crate::env::callback::invoke;
pub use crate::env::loader::load_ns;

/// Load pre-built IR from a serialized bundle into the IR cache.
/// Walks all namespaces, matches bundle keys to runtime arity IDs.
/// Returns the number of arities loaded.
pub fn load_prebuilt_ir(globals: &Arc<GlobalEnv>, bundle: &IrBundle) -> usize;

/// IR lowering helpers (in submodule `lower`):
///
/// `lower_arity(name, params, rest, destructure_params, destructure_rest, body,
///     ns, env, is_async)` — ANF lowering only.
/// `lower_and_optimize_arity(name, params, rest, destructure_params,
///     destructure_rest, body, ns, env, is_async)` — also runs
///     region-optimization.  Both accept `is_async: bool` from the `CljxFn` and
///     propagate it to `IrFunction::is_async`.
///
/// `destructure_params: &[(usize, Form)]` carries the original destructuring
/// patterns for parameters the interpreter replaced with gensym placeholders
/// (paired with their index into `params`); `destructure_rest: Option<&Form>`
/// is the rest parameter's pattern when it is itself destructured.  Both are
/// expanded into explicit bindings in the IR prologue, so destructured-param
/// arities now lower to the IR/JIT tiers instead of falling back to the
/// tree-walker.
pub mod lower {
    pub fn lower_arity(..., is_async: bool) -> Result<IrFunction, LowerError>;
    pub fn lower_and_optimize_arity(..., is_async: bool) -> Result<IrFunction, LowerError>;
    /// Like lower_and_optimize_arity, but also returns the (ns, name) set of
    /// cross-defn externals the optimizer consulted (invalidation deps).
    pub fn lower_and_optimize_arity_tracked(..., is_async: bool)
        -> Result<(IrFunction, Vec<(Arc<str>, Arc<str>)>), LowerError>;

    // Phase 10.7 — the two halves of lowering, split for background use:
    /// Macro-expand a body on the calling thread (macros need the interpreter).
    /// `bound` has the function's name, its params and the names in their
    /// destructuring patterns (`arity_locals`).
    pub fn macroexpand_body(body: &[Form], env: &mut Env, bound: &[Arc<str>]) -> Vec<Form>;
    /// Env-free lowering of an already-expanded body; callable off-thread.
    /// `arity_id: Some(id)` uses defn_registry::snapshot_externals (atomic
    /// dependent recording, required off the mutator thread); `None` uses the
    /// legacy externals_for (synchronous callers record dependents themselves).
    pub fn lower_expanded_arity(name, params, rest, destructure_params,
        destructure_rest, expanded_body, ns, shadows: &CoreShadows,
        globals_id: u64, arity_id: Option<u64>, do_optimize: bool,
        is_async: bool)
        -> Result<(IrFunction, Vec<(Arc<str>, Arc<str>)>), LowerError>;

    /// What `ns` binds that `clojure.core` also publishes, for the lowerer's
    /// call-position core check (issue #337).  Reads the namespace tables, so
    /// it must be sampled on the mutator thread — `lower_arity` does it for
    /// its callers, and `tiered::apply` does it before enqueueing a background
    /// lowering request.  Also snapshots `ns`'s aliases, which lowering
    /// resolves to real namespaces (issue #557).
    pub fn core_shadows_for(globals: &GlobalEnv, ns: &str) -> CoreShadows;
}

/// Cross-defn IR registry (in submodule `defn_registry`, Phase 10.5):
/// `globals_id` is `GlobalEnv::id` — a counter value, so a dropped runtime
/// never leaks its registrations to the next one built.  The tables are
/// process-global but runtime-owned (#508): `Tiers`' `Drop` calls
/// retire_runtime and `Tiers::sweep` calls retire_arities, so neither a dead
/// runtime nor an evicted arity keeps its IR alive through the registry.
pub mod defn_registry {
    /// (arity_id, param_count, is_variadic, ir)
    pub type ArityRegistration = (u64, usize, bool, Arc<IrFunction>);
    pub fn register_defn(globals_id: u64, ns, name, arities: Vec<ArityRegistration>);
    /// Per-(ns, name) generation, bumped by on_redefined.  Sample it *before*
    /// checking that a fn is its var's current binding (#505).
    pub fn binding_generation(ns, name) -> u64;
    /// register_defn only if `generation` is still current; the background
    /// worker uses this so a retained old fn (var since rebound) is never
    /// published as the current binding's implementation.
    pub fn register_defn_if_current(globals_id, ns, name, generation: u64, arities) -> bool;
    pub fn externals_for(globals_id: u64, referenced) -> Vec<ExternalDefn>;
    pub fn record_dependents(globals_id, arity_id, used);
    /// Phase 10.7: externals_for + record_dependents in one step, atomic with
    /// respect to on_redefined (holds the registry lock across the edge write).
    /// The background worker must use this — see lower_worker.rs.
    pub fn snapshot_externals(globals_id, arity_id, referenced) -> Vec<ExternalDefn>;
    pub fn on_redefined(ns, name) -> Vec<u64>;   // dependents to invalidate
    pub fn relower_pending() -> bool;            // dispatch fast-path check
    pub fn relower_marked(arity_id) -> bool;     // peek without consuming (dispatch)
    pub fn take_relower(arity_id) -> bool;       // consume (lowering worker only)
    pub fn install_invalidation_hook();          // idempotent; var-rebind hook
    /// Drop a dead runtime's registrations, dependent edges and relower marks.
    pub fn retire_runtime(globals_id);
    /// Drop registrations containing evicted arities + their outgoing edges.
    pub fn retire_arities(globals_id, arity_ids: &[u64]);
}
```

### IR dispatch flow

1. `GlobalEnv::call_cljrs_fn` routes to `tiered::apply::call_cljrs_fn` when the runtime's
   `ExecutionMode` is `Tiered` or `TieredNoJit`
2. On each call, it checks `globals.ir_cache().get(arity_id)` for a lowered IR function
3. If cached **and not async**: executes via `ir_interp::interpret_ir` (register-file interpreter)
4. If not cached **or async**: counts the call (`jit_state::record_interp_call`, Phase 10.7 —
   see "Background lowering" below) and falls back to `interp::apply::call_cljrs_fn`
   (tree-walking).  An `^:async` call first dispatches through the async runtime hook: on
   native targets `cljrs-async` runs the body on a fiber via `env::apply::apply_fn_body`
   (which skips async dispatch); on wasm32 it runs `eval_async`.
5. How IR gets into the cache:
   - **Warm-threshold background lowering (default, Phase 10.7)**: when a function's
     tree-walked call count crosses `ir_threshold()` (default 50), the dispatch seam
     macro-expands its arity bodies on the calling thread and enqueues them to the
     `cljrs-ir-lower` worker, which lowers + optimizes off-thread and publishes via
     `IrCache::store`.
   - **Eager lowering (opt-in, `CLJRS_EAGER_LOWER=1`)**: `GlobalEnv::on_fn_defined`
     calls `ir_interp::eager_lower_fn` for a tiered runtime whose tier state has
     reached `Ir`, so new `fn*` definitions are lowered immediately.
   - **Pre-built bundles**: `load_prebuilt_ir` — public API for embedders, called by
     nothing in this workspace. `cljrs ir build` writes the bundles it consumes.
   The resulting `IrFunction::is_async` flag matches the `CljxFn::is_async` attribute.
6. `eval_call` in `interp` routes `Value::Fn` calls through `GlobalEnv::call_cljrs_fn`
   rather than calling the tree-walker directly, so IR-cached arities are used on
   direct call paths too
7. JIT tier: before the IR cache, and only when the tier state is `Jit`
   (`ExecutionMode::Tiered`), `call_cljrs_fn` checks `jit_state::get_native_fn(arity_id)`
   for compiled native code and, if present, dispatches to it.  `call_jit_native` brackets
   the native call with: a frame epoch (code unloading), GC roots for the caller env and
   args, **an eval context** (rt_abi bridges — `rt_call`, `rt_load_global`, the HOF
   bridges — dispatch through `env::callback`; without it they silently return nil),
   and an alloc frame.  After the call it takes any pending exception stashed by an
   uncaught native `(throw …)` and re-raises it as `EvalError::Thrown` (same in
   `try_osr_enter` for OSR entries)

With GC enabled, the IR cache computes register retirement lists once per
snapshot. Call setup roots arguments until the register file takes ownership
and preserves named bindings for implicit `LoadLocal` reads. The interpreter
clears registers at last use and on the chosen control-flow edge. Loop header
phis stay rooted through the OSR transfer attempt.

Owned `TieredNoJit` calls also hand off dead operands before generic calls through
`apply_value` and specialized `reduce`. This releases obsolete shadow roots and
allocation roots while the callee is running. Borrowed and OSR-capable calls keep
their allocation-root contracts.

### Background lowering & cold-IR eviction (Phase 10.7)

The default tiering pipeline is count-driven end to end:

```
Tier 0 tree-walk ──(ir_threshold, 50 calls)──▶ background lower ──▶ Tier 1 IR
Tier 1 IR ──(jit_threshold, 1000 calls; counter restarts at IR publish)──▶ Tier 2 JIT
```

- The crossing call macro-expands the fn's arity bodies **on the calling
  thread** (macros are user Clojure functions and need the interpreter), then
  ships a `LowerRequest` (plain `Form` data) to the `cljrs-ir-lower` worker.
  The worker is not a GC mutator: it only runs the Env-free half of lowering.
- Skipped: macros, async fns, capturing closures, bootstrap-era definitions
  (arity id below the watermark the runtime builder snapshots), and
  fns defined in builtin-source namespaces (clojure.test, clojure.string, …).  Background lowering targets **user code only**:
  shipped namespaces only ever reached the IR tiers under opt-in eager
  lowering, and some of their patterns are known to miscompile (see TODO.md
  Phase 10.7 notes).
- Rebind safety: `snapshot_externals` records dependent edges atomically with
  reading the registry, and the worker is the only consumer of relower marks —
  after `store_cached` it re-peeks the mark and re-lowers (≤3 attempts) if a
  rebind landed mid-flight.  The dispatch seam only peeks
  (`relower_marked` + `lower_queued` dedup) and enqueues.
- Cold eviction: `Cached` entries track last access; `ir_cache::sweep_idle`
  runs at the stop-the-world reclaim pass over every live runtime's cache and
  evicts entries idle past
  `CLJRS_IR_CACHE_TTL` (default 600 s) — deliberately *colder* than native
  code.  Entries backing published native code or an in-flight compile are
  never evicted (deopt fallback); `Unsupported` markers are kept forever.
  Eviction drops the `JitEntry` (the fn can re-warm) and stales any OSR code.
- Knobs: `CLJRS_IR_THRESHOLD` / `set_ir_threshold` / `--ir-threshold N`
  (0 disables background lowering), `CLJRS_IR_CACHE_TTL`, `CLJRS_NO_IR`
  (kills all IR), `CLJRS_EAGER_LOWER=1` (restores eager lowering — also the
  escape hatch for the known limitation that a long-running loop entered at
  Tier 0 cannot tier up mid-call, since the tree-walker has no OSR).

### Worker synchronization (`sync`, issue #510)

Process-wide, observable state for the background lowering and JIT compile
workers, so tests can order events against them without sleeping.

```rust
pub enum Phase { Dequeued, Lowered, Published }   // lowering-worker checkpoints
pub enum Worker { Lower, Jit }
pub struct SyncTimeout { waiting_for, last_phase, pending_lower, pending_jit } // Display + Error

pub fn note_enqueued(Worker);        // count a request before handing it over
pub fn note_finished(Worker);        // ... and when it is done (or refused)
pub fn pending(Worker) -> usize;     // accepted and not yet finished
pub fn checkpoint(Phase, name: Option<&str>); // worker side; parks if the phase is armed
pub fn note_invalidated();           // a rebind dropped dependent IR
pub fn invalidations() -> u64;

pub fn pause_at(Phase);              // the next request to reach Phase parks
pub fn release();                    // disarm and unpark
pub fn wait_paused(Phase, Duration) -> Result<(), SyncTimeout>;
pub fn wait_idle(Duration) -> Result<(), SyncTimeout>; // nothing queued or running
```

`Lowered` is reached once per arity after its externals are snapshotted and
before its IR is stored; `Published` after the rebind re-check succeeded and
before the defn is registered for cross-defn optimization.  The JIT backend in
`cljrs-compiler` counts its compile requests through `note_enqueued` /
`note_finished`.  With no pause armed the cost is one uncontended mutex
acquisition per request per phase.

### Per-runtime tier state (`tiers`)

`Tiers` is the Tier-1 + Tier-2 state of one runtime, owned by its `GlobalEnv`
and reached through it:

```rust
pub struct Tiers { /* IrCache + JitState */ }

impl Tiers {
    pub fn globals_id(&self) -> u64;               // identity of the owning runtime
    pub fn ir_cache(&self) -> &IrCache;            // Tier-1 lowered IR
    pub fn jit(&self) -> &JitState;                // Tier-2 counters + native code
    pub fn handle(&self) -> Weak<Tiers>;           // for a background worker's request
    pub fn sweep(&self, now, ttl_secs) -> Vec<u64>;// TTL evict IR + drop its JIT bookkeeping
                                                   // and its defn_registry registrations
}

impl Drop for Tiers { /* defn_registry::retire_runtime(globals_id) */ }

pub fn live() -> Vec<Arc<Tiers>>;                  // every live runtime's tier state
pub fn sweep_idle(now, ttl_secs) -> Vec<u64>;      // STW reclaim hook: sweep them all
```

`GlobalEnv::tiers()`, `::ir_cache()`, `::jit()`, and `::jit_backend()` are the
accessors dispatch uses.  Two runtimes in one process never read, evict,
promote, or deoptimize each other's code, and dropping one releases its IR
and stales its published native code (`^:async` poll functions excepted —
they are registered outside the epoch-tagged code cache and live for the
process).

Background workers cannot hold an `Arc<GlobalEnv>` (it owns `GcPtr`s and is
not `Send`); `Tiers` is `Send + Sync`, so a lowering or compile request
carries `Tiers::handle()` and the worker publishes into exactly the runtime
that asked — or finds it dropped and discards the result.  `live()` exists for
the one path with no runtime in hand at all: `Var::bind`'s rebind
notification.

### The JIT seam (`backend`)

```rust
pub trait JitBackend: Send + Sync {
    fn enqueue_function(&self, tiers: Weak<Tiers>, arity_id: u64, ir: Arc<IrFunction>);
    fn enqueue_osr(&self, tiers: Weak<Tiers>, arity_id: u64, header: u32, ir: Arc<IrFunction>);
    fn mark_stale(&self, epoch: u64);
    fn take_pending_exception(&self) -> Option<Value>;
    fn deopt_sentinel(&self) -> usize;
}
```

One optional-system seam, installed per runtime by
`cljrs_compiler::jit::install(&runtime)` (`JitState::install_backend`).  It
replaces the five process-global `OnceLock` hooks this module used to carry
(enqueue, OSR enqueue, stale-epoch, pending-exception, deopt-sentinel) plus
the async-compile hook in `env::async_hook`: the *state* those hooks reached
is now runtime-owned, and only the call into the compiler remains — which is
unavoidable, since `cljrs-compiler` depends on this package.

### JIT state & code unloading (`jit_state`)

`JitState` is one runtime's Tier-2 state.  Public surface (methods on
`GlobalEnv::jit()`):

```rust
pub fn install_backend(&self, backend: Arc<dyn JitBackend>);
pub fn backend(&self) -> Option<&Arc<dyn JitBackend>>;
pub fn record_interp_call(&self, arity_id) -> bool;      // Tier-0 accounting; true = snapshot+enqueue
pub fn lower_queued(&self, arity_id) -> bool;            // dedup gate for the warm/relower paths
pub fn mark_lower_queued(&self, arity_id);               // set on accepted enqueue
pub fn clear_lower_queued(&self, arity_id);              // worker re-arms after abandoning an arity
pub fn on_ir_published(&self, arity_id);                 // worker: restart counter at IR publish
pub fn evict_entry_if_cold(&self, arity_id) -> bool;     // TTL sweep: drop entry unless native/queued
pub fn stale_osr_code(&self, arity_id);                  // TTL sweep: stale published OSR entries
pub fn compile_queued(&self, arity_id) -> bool;          // TTL sweep: in-flight JIT needs the IR
pub fn pins_ir(&self, arity_id) -> bool;                 // TTL sweep: native published or compile queued
pub fn set_bootstrap_watermark(&self, w: u64);           // the runtime builder snapshots the boundary
pub fn is_bootstrap_arity(&self, arity_id) -> bool;      // bootstrap fns excluded from background lowering
pub fn record_call(&self, arity_id, ir_func, profile_args);  // bump counter + arg-type profile; enqueue when hot
pub fn arg_type_profile(&self, arity_id) -> Option<Vec<u8>>; // per-param bitmasks (PROFILE_LONG/_DOUBLE/_OTHER)
pub fn store_native_fn(&self, arity_id, ptr, epoch);     // worker publishes compiled code
pub fn get_native_fn(&self, arity_id) -> Option<(*const (), u64)>;  // (fn_ptr, epoch)
pub fn take_native_epoch(&self, arity_id) -> Option<u64>;// on redefinition: null ptr, drop entry, return epoch
pub fn stale_native_code(&self, arity_id);               // null ptr + hand epochs to the backend (10.5)
// Drop: hands every still-published epoch to the backend, so a dropped
// runtime's compiled modules are reclaimed instead of leaking in the
// process-global code cache.
pub fn take_pending_exception(&self) -> Option<Value>;   // uncaught native throw, taken at the dispatch seam

// Deoptimization (Phase 10.6):
pub fn is_deopt_result(&self, ptr: *const Value) -> bool;// dispatch seam: did the entry guard fail?
pub fn record_deopt(&self, arity_id);                    // count a guard failure; past deopt_limit():
                                                         // unpublish + stale the specialized code, ban
                                                         // the arity from re-specialization
pub fn specialization_allowed(&self, arity_id) -> bool;  // worker: may this arity be specialized?
```

Process-wide items in the same module — configuration and thread state, not
runtime state:

```rust
pub fn set_jit_threshold(t: u32) / jit_threshold() -> u32;   // calls before compile (default 1000)
pub fn set_ir_threshold(t: u32)  / ir_threshold() -> u32;    // Tier-0 calls before background lowering
                                                             // (default 50; u32::MAX disables)
pub fn set_osr_threshold(t: u32) / osr_threshold() -> u32;   // back-edges before an OSR compile
pub fn deopt_limit() -> u32;                                 // CLJRS_JIT_DEOPT_LIMIT (default 10)
pub fn push_jit_frame(epoch) -> JitFrameGuard;   // mark a native frame live for its call
pub fn current_jit_epoch() -> Option<u64>;       // innermost native frame's epoch (closure-escape pinning)
pub fn live_epochs() -> HashSet<u64>;            // epochs with a live frame (call at STW only)
pub use cljrs_ir::MAX_NATIVE_ARITY;              // 64
pub unsafe fn dispatch_jit_call(fn_ptr, args) -> *const Value;  // panics above MAX_NATIVE_ARITY
```

`dispatch_jit_call` is the only entry into compiled code by argument count
(direct calls, OSR entries, compiled closures).  `record_call` never enqueues
a function whose `max_dispatch_arity()` exceeds `MAX_NATIVE_ARITY`, so it
stays at Tier 1.

Frame tracking is per *thread*, not per runtime: one thread can hold native
frames from several runtimes, and reclamation asks whether any thread is
executing a module.

`call_jit_native` checks `is_deopt_result` on every native return: a
specialized function whose entry type guard failed returns the compiler's
sentinel *before any side effect*, so the seam simply re-executes the call at
Tier 1 (`execute_ir`) — exact interpreter semantics for the violating call.

Type profiles (Phase 10.6): `record_call` ORs each positional argument's type
class (`PROFILE_LONG` / `PROFILE_DOUBLE` / `PROFILE_OTHER`) into
`JitEntry::arg_profile` until the compile is queued; variadic arities profile
only the fixed prefix (the rest-list param is padded `PROFILE_OTHER` so it can
never be specialized).  The JIT worker reads the snapshot via
`arg_type_profile` to choose per-parameter specializations.

Each native call brackets itself with `push_jit_frame(epoch)` so the JIT code
cache can free a superseded module only once no frame is executing it
(`live_epochs` scanned at the stop-the-world GC safepoint).

### OSR — on-stack replacement (Phase 10.4)

A single hot call containing a `loop*`/`recur` never returns to re-dispatch, so
the invocation counter cannot promote it.  Instead:

1. `interpret_ir_with_osr` (the dispatch path used by `apply::execute_ir`,
   which passes the arity ID) counts back-edges per `RecurJump` target.  The
   counters are local to one execution on purpose: hot-within-one-call is
   exactly the case invocation tiering misses.
2. Crossing `osr_threshold()` calls `JitState::osr_request`, which enqueues
   `(arity_id, header_block, IrFunction)` on the runtime's backend exactly once.
3. The worker builds the OSR-entry variant (`cljrs_ir::osr::build_osr_function`),
   compiles it, and publishes `(fn_ptr, epoch, live_ins)` via `store_osr_fn`.
4. At each subsequent loop-header entry (after φ resolution, so the loop
   variables are current), the interpreter polls `osr_poll`; on `Ready` it
   snapshots the live-in registers and calls the native entry
   (`try_osr_enter`) — the native frame finishes the loop *and* the rest of
   the function, and its return value becomes the call's result.

OSR `JitState` surface (plus the process-wide `set_osr_threshold` /
`osr_threshold` above):

```rust
pub fn osr_request(&self, arity_id, header, ir_func);  // idempotent compile request
pub fn osr_poll(&self, arity_id, header) -> OsrPoll;   // NotRequested | Pending | Ready(OsrSlot) | Failed
pub fn store_osr_fn(&self, arity_id, header, ptr, epoch, live_ins);  // worker publishes
pub fn mark_osr_failed(&self, arity_id, header);       // worker declines; interpreters stop polling
pub fn take_osr_epochs(&self, arity_id) -> Vec<u64>;   // on redefinition: drop entries, return epochs
```

With no backend installed `osr_request` marks the header failed immediately,
so interpreters stop polling instead of waiting for a compile that will never
come.

`OsrSlot { fn_ptr, epoch, live_ins }` carries the interpreter registers to pass
(in parameter order); the transfer uses the same rooting + `push_jit_frame`
protocol as ordinary JIT-native calls.  Scratch regions opened before the loop
stay open across the transfer (the OSR variant drops their `RegionEnd`s) and
unwind with the interpreter frame.

### Special-form coverage in the IR interpreter

Several `clojure.core` entries are sentinel stubs that error unconditionally
when called through the normal function-call path — the real logic lives in
`eval_call`'s special-form dispatch.  `ir_interp.rs` handles all of them
without going through the stubs:

| Operation | How handled in IR |
|---|---|
| `swap!` (`KnownFn::AtomSwap`) | `interp::apply::eval_swap_bang` |
| `with-bindings*` (`KnownFn::WithBindings`) | `interp::apply::eval_with_bindings_star` |
| `volatile!` | `dispatch_sentinel_by_name` → `eval_volatile` |
| `vreset!` | `dispatch_sentinel_by_name` → `eval_vreset_bang` |
| `vswap!` | `dispatch_sentinel_by_name` → `eval_vswap_bang` |
| `make-delay` | `dispatch_sentinel_by_name` → `make_delay_from_fn` |
| `alter-var-root` | `dispatch_sentinel_by_name` → `eval_alter_var_root` |
| `vary-meta` | `dispatch_sentinel_by_name` → `eval_vary_meta` |
| `send` / `send-off` | `dispatch_sentinel_by_name` → `eval_send_to_agent` |
| `with-out-str` (`KnownFn::WithOutStr`) | native: `push_output_capture` → apply body thunk → `pop_output_capture` (the clojure.core var is a nil stub and must never be called) |
| `(.method target args…)` interop | `dispatch_sentinel_by_name` intercepts dot-prefixed `CallDirect` names → `interp::apply::dispatch_method` |

Both `Inst::Call` (where the callee register holds a sentinel `NativeFunction`)
and `Inst::CallDirect` (where the callee is named directly) are intercepted.

`load_global_value` additionally mirrors `eval_symbol`'s whole-symbol lookup:
when `(ns, name)` resolution fails, it retries `"{ns}/{name}"` in the defining
namespace (with the clojure.core refers fallback), so slash-named builtins
like `Math/abs` — registered in clojure.core under their full name but split
by the lowerer — resolve at Tier 1 exactly as they do tree-walked.
(`rt_load_global` in cljrs-compiler does the same for compiled code.)

---

## Features

| Feature | Default | Effect |
|---|---|---|
| `no-gc` | off | Forwards to `cljrs-gc/no-gc` and `cljrs-value/no-gc`; switches `env::gc_roots`, `interp::special`, and `interp::apply` to the region/`StaticArena` allocation protocol |
| `deps` | **on** | Enables `cljrs-project/vcs` and installs the `cljrs-project`-backed [`VcsProvider`](#vcs-submodule) in `GlobalEnv::new`, so versioned vars (`ns/name@commit`) resolve out of git history and `:verify-commit-signatures` can check signatures |
| `regex-full` | **on** | Forwards `cljrs-value/regex-full`: `Value::Pattern` uses the `regex` crate |
| `small-regex` | off | Forwards `cljrs-value/small-regex`: `Value::Pattern` uses `regex-lite` instead, dropping ~277 KB of text at the cost of Unicode character classes. `regex-full` wins if both are on, so this needs `--no-default-features` — and `deps` off as well, since `cljrs-project/vcs` pulls `regex` in through `pgp`. See [cljrs-value's README](../cljrs-value/README.md#features) |

### Turning `deps` off

`--no-default-features` drops the whole gitoxide/rPGP/`ssh-key` tree — roughly
290 transitive crates, or three quarters of a minimal embedding's build — for
anything that links the interpreter but never resolves a git-hosted dependency:
an editor plugin, a sandboxed evaluator, `cljrs-tx`, an embedded host. It is
also the first prerequisite for any `no_std`/embedded profile, since none of
those crates build for a bare-metal target.

What changes when it is off:

* `GlobalEnv::vcs()` returns `None`, so every source file is treated as living
  outside a git repository. Versioned resolution then works only against
  sources embedded at AOT-compile time; a live fetch reports the existing
  "not in a git repository" error.
* `check_commit_signature` **fails** rather than passing when
  `:verify-commit-signatures` is on — a build that cannot verify must not
  silently accept.
* `load_trusted_signers` returns 0.

The `GlobalEnv` field holding the provider is present in either configuration,
so the struct's layout does not vary with the feature and an embedder cannot be
caught out by Cargo feature unification. An embedder that wants git without
`cljrs-project` can implement `VcsProvider` itself and install it with
`set_vcs_provider`; passing `None` there also lets a sandboxed host *remove*
the default provider at runtime.

---

## Dependencies

| Crate | Role |
|-------|------|
| `cljrs-types` | `Span` |
| `cljrs-gc` | `GcPtr<T>`, alloc frames, safepoints |
| `cljrs-value` | `Value`, `CljxFn`, persistent collections, `shared`, `regex::Pattern` (the regex engine is selected there, not here) |
| `cljrs-reader` | `Form` AST and `Parser` |
| `cljrs-ir` | IR types (`IrFunction`, `Block`, `Inst`, `IrBundle`) and lowering |
| `tracing` / `tracing-subscriber` (non-WASM) | the `gc`/`env`/`ir`/`jit` diagnostic targets, and the `logging` module that filters and installs them |
| `cljrs-project` | `config` — project configuration consulted by the namespace loader (always; no external dependencies of its own). `vcs` (non-WASM, `deps` feature) — git history access for versioned namespace resolution. Never `vcs-net`: the interpreter reads local repositories and never fetches, so no HTTP/TLS stack is linked. |
| `num-bigint`, `num-rational`, `bigdecimal`, `num-traits` | numeric tower |
| `rand`, `rpds`, `uuid` | builtin implementations |
| `log`, `thiserror` | diagnostics and error derivation |

## Fiber monitors and blocking primitives

`env::monitor::enter(&Value) -> ValueResult<MonitorGuard>` acquires an object monitor.
`MonitorGuard` releases one reentrant acquisition on drop and stays on its creating thread.
The caller must root the object while a guard or waiter retains its address.

Monitor owners use `cljrs_value::types::Realizer`, which distinguishes fibers on the same isolate thread.
A waiting fiber parks without an OS lock. Carrier code receives an error if the owner is a fiber on that thread.
A different OS thread can still wait on the Condvar.
The final owner or waiter removes its own registry entry. Acquisition does not scan the monitor table.

The Clojure `locking` macro calls `locking-call` with a zero-argument callback.
The callback retains the monitor through parks and releases it on return, error, or cancellation.
`deref`, synchronous `await`, `sleep`, `Thread/sleep`, `slurp`, and `spit` use the optional parking hooks.
Sequence builtins and macro conversion use `LazySeq::try_realize` to report realization errors without caching carrier wait errors.
Native CLI and AOT entry points create root fibers for top-level evaluation.

`env::monitor::monitor_enter(&Value) -> ValueResult<()>` acquires an explicit monitor.
`env::monitor::monitor_exit(&Value) -> ValueResult<()>` releases one explicit acquisition.
The Clojure functions are `monitor-enter` and `monitor-exit`.
An exit without an explicit acquisition in the current computation returns an error.
The per-fiber `HELD_MONITORS` slot traces retained objects.
`env::monitor::MonitorCleanup` releases unmatched acquisitions on drop.
Native fibers install this cleanup guard, including during cancellation.
Synchronous callers outside fibers must pair explicit acquisitions with `monitor-exit` or install a `MonitorCleanup` guard.
Legacy async tasks cannot retain explicit monitors because those tasks share the root mutator.
`env::monitor::AsyncMonitorScope::enter() -> AsyncMonitorScope` marks each poll of these tasks.
Its drop restores the caller's state. Explicit monitor calls from synchronous helpers also reject this task context.

Evaluation and function boundaries convert trait realization failures to catchable Clojure errors.
The IR interpreter installs one boundary per function execution.
Atoms and identifier lookups need no realization boundary.
Lexical scope guards remove `let` and `loop` frames on errors and unwinds.
Native callback guards restore the eval context on unwinds.

Multimethod dispatch borrows registry tables for scalar dispatch values and scalar hierarchy tags.
Other values use traced snapshots and release registry locks before equality or formatting can run user code.

## Restricted native blocking form

`(blocking & calls)` and `cljrs.fiber/blocking` expand each call into `clojure.core/blocking-call`.
`blocking-call` accepts a native function and its evaluated arguments.
It roots the function and arguments, then calls `NativeFn::call_blocking`.
Unsupported functions return an error before their native body runs.
The form returns the last result, or nil for no calls.

```clojure
(require '[cljrs.fiber :as fiber])
(let [path "data.edn"]
  (fiber/blocking (host/read-text path)))
```

`host/read-text` must provide a typed native adapter, such as a fixed-arity `#[export]` function.
Arguments can contain ordinary Clojure expressions. Their evaluation and conversion stay on the isolate.
Native inputs and outputs must implement `Send + 'static`.
Clojure closures and native functions without an adapter are rejected.
A native fiber parks during worker execution. Outside a fiber, the call runs synchronously.

`AsyncRuntime::spawn_fiber_call(callee, args, env) -> EvalResult` dispatches an
ordinary function into a fiber. The default implementation delegates to
`spawn_async_call` for runtimes without fiber support.

`AsyncRuntime::take_if_channel(&val) -> Option<EvalResult>` lets `await` take from the
runtime's channels (what `go` returns): it parks or blocks and keeps the channel rooted
while waiting, and returns `None` for any other value (the default). On wasm32, which
cannot park, it returns a ready value or `nil` for a closed channel, and errors when the
take would block; `await_value_sync` treats unsettled futures and promises the same way. The tree-walker and
the IR interpreter both use it through `interp::eval::await_value_sync(val, globals)`,
which dereferences futures and promises and returns other values unchanged.

`macroexpand_all` expands the operand of reader dereference (`@`). Thus AOT
and IR lowering expand `@(future ...)` before they compile the future body.

Native JIT and OSR dispatch preserve resource-limit errors through
`JitBackend::take_pending_resource_error() -> Option<ValueError>` and the matching
`JitState` method. Gas exhaustion and memory-limit faults bypass Clojure catch clauses.

In `no-gc` builds, dynamic binding frames own one replaceable lease per bound Var.
A `set!` update replaces that Var's cached ownership.
Values written by nested calls remain valid after those calls release their scratch storage.
Object-array writes use the destination ownership barrier before storing an element.

No-GC final raw results retain their backing regions at explicit program-lifetime boundaries.
Dynamic binding writes compact small immutable scalars and reuse existing compact copies.
Regional destinations retain backing scopes through ownership edges. Pending sequences and mutable identities preserve their original objects.

No-gc recur values use a lease owned by the function or loop trampoline.
Each iteration replaces this lease before it releases the previous iteration.
Atom and volatile updates evaluate in the current allocation context.
The cells lease new contents and release replaced contents after their last consumer releases them.
Update callbacks and watches hold temporary leases for the previous contents.

The no-GC evaluator bounds temporary reads with `region::ReadScope`.
The public evaluator enters this scope once. Recursive form evaluation uses the direct interpreter entry.
Each call and loop iteration bounds its own temporary reads.
Body statements share the enclosing allocation and read scope. This permits updates to outer mutable containers.
Only the final escaping result receives program-lifetime publication.
Definition expressions use scratch storage. Namespace and Var containers remain permanent, while Var payloads use replaceable leases.
Protocol method registration transfers function ownership before it stores the implementation.
Atom and volatile update callbacks use cached snapshots for previous contents.
Their returned values acquire caller ownership, including shared children from earlier versions.
Cell payloads preserve structural sharing and identity. Small immutable scalar copies retain a stable logical identity.
Replacement releases obsolete ownership edges.
Native and IR closures share one immutable capture slice between execution and tracing.


`interp::eval::eval_discard(form: &Form, env: &mut Env) -> EvalResult<()>` evaluates an ignored form result.
No-GC builds use one temporary arena for the form and publish errors before releasing it.
Namespace loading and bootstrap evaluation use this entry point.
`interp::eval::publish_result(result: EvalResult, recur: Option<&mut RegionLease>) -> EvalResult` is available under no-GC.
It applies the shared return, thrown-value, and recur ownership policy before a producing scope closes.
Definition initializers and function bodies use this policy, including early errors.
Dynamic binding frames own one replaceable lease per variable.

No-GC definitions pack immutable data and metadata before the initializer scratch scope closes.
Function and atom roots use separate small regions. Immutable aliases keep their logical identities.
Borrowed reads remain scoped; explicit escaping raw results use result publication.
Protocol and multimethod dispatch borrow ownership cached beside the implementation.

Standalone macro-expansion APIs keep their temporary values in a scratch scope under no-GC.
They release successful temporary values after building the returned Rust form and publish thrown errors before teardown.


Native calls through `env::apply_value` register their function name and cached
`diagnostic_id` with `cljrs_gc::fiber::native_frame`. The native driver uses this name for stall diagnostics.
Interpreter and IR safepoints return a fiber-specific stack-overflow error before
recursion reaches the guard page. Automatic-yield cancellation uses the uncatchable
resource-error path to return safely through compiled native frames.
