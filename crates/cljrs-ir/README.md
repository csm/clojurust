# cljrs-ir

Intermediate representation types shared between the clojurust compiler
(`cljrs-compiler`) and the tiered interpreter (`cljrs_runtime::tiered`).

The IR is a control-flow graph of basic blocks in A-normal form (ANF) with SSA
phi nodes at join points.  Every sub-expression is bound to a named temporary
(`VarId`), and control flow is explicit via `Terminator`s.

**Purpose:** Extracted into its own crate so that both `cljrs-runtime` (the
`tiered` IR interpreter, Tier 1 execution) and `cljrs-compiler` (Cranelift
codegen, Tier 2) can depend on the same types without a circular dependency.

---

## File layout

```
src/
  lib.rs  — all IR types: IrFunction, Block, Inst, Terminator, VarId, BlockId,
             KnownFn, Effect, Const, ClosureTemplate, RegionAllocKind,
             SuspendKind.  Async-state-machine instructions (StateStore,
             StateLoad, AsyncSuspend, AsyncResume) and the poll-function markers
             on IrFunction (is_async_poll_fn, async_resume_blocks) live here.
  fnref.rs — the one exhaustive definition of function-reference sites
             (subfunction names, AllocClosure arity names, CallWithRegion /
             CallDirect targets): visitors and the tree remapper that every
             clone/rename pass must use (issue #509)
  verify.rs — function-reference verifier: unique definitions, targets
             resolve under the engines' lookup rules, calling conventions
             (hidden region param, arity) match; PassChecker runs it at every
             optimize_with_externals pass boundary in debug builds
  liveness.rs — backward operand liveness for async lowering and owned IR calls,
                with phi inputs attributed to their predecessor edges
  osr.rs  — OSR-entry transform (Phase 10.4): build_osr_function rewrites a
             function so its entry jumps straight to a hot loop header, with
             live-in values (loop φs + pre-loop defs) arriving as parameters
  lower/
    mod.rs      — re-exports: lower_fn_body, lower_fn_body_destructured,
                  lower_fn_body_shadowed, lower_fn_body_shadowed_kwargs,
                  CoreShadows, analyze, inline, optimize, EscapeContext …
    async_lower.rs — async state-machine lowering (Phase H): rewrites an
                  `^:async` IrFunction into a non-async poll function
                  (is_async_poll_fn) whose control flow is an explicit resumable
                  state machine.  Splits blocks at each `await`, threads values
                  live across a suspend through the CljxStateMachine's slot array
                  (StateStore/StateLoad), and emits AsyncSuspend/AsyncResume.
                  SSA phi-edge liveness keeps loop-init values out of save sets;
                  resume blocks are phi-free so the codegen dispatch jump needs
                  no phi args.  Lowers `await` only; channels/spawn return
                  AsyncLowerError::Unsupported (interpreter fallback kept)
    anf.rs      — ANF lowering: Form AST → IrFunction (pure Rust).  Also
                  `collect_defined_names`, which reads the `def`s out of the
                  unit being lowered so its own definitions shadow core.
                  Closures
                  capture only the enclosing locals their (fully macro-expanded)
                  body references (`collect_symbol_names`, a conservative
                  free-variable over-approximation), not every local in scope.
                  `desugar_pre_post_conditions` rewrites `{:pre [...] :post [...]}`
                  maps at the head of a function body into `(assert ...)` forms
                  (binds `%` to the return value in `:post` conditions).
    context.rs  — LowerCtx builder state used by anf.rs; also
                  `core_call_name`, the call-position check that decides
                  whether a head symbol really is a clojure.core name
    dispatch_family.rs
                — `DISPATCH_FAMILY` / `in_dispatch_family`: the one definition
                  of the datatype, protocol and multimethod family (surface
                  names AND the `*` primitives they expand to).  Read by
                  anf.rs and by cljrs-compiler's `needs_interpreter` /
                  `expanded_needs_interpreter`
    escape.rs   — worklist-based escape analysis; inter-procedural via EscapeContext
    inline.rs   — inlining pass: splices small callees into call sites
    interop.rs  — `is_method_sugar`: the one definition of the `.method` /
                  `.-field` head predicate, read by anf.rs, by cljrs-runtime's
                  evaluator and async evaluator, and by the AOT driver
    known.rs    — symbol → KnownFn resolution, the `clojure.core` qualifier
                  check (core_name) and CoreShadows (what the lowering
                  namespace binds instead of core, and its aliases)
    optimize.rs — region-allocation promotion; dominator/post-dominator CFG analysis
    regionalize.rs — stage-4 cross-function region promotion: clones callees
                     whose `Returns` allocs are NoEscape at a call site, wraps
                     the call site in RegionStart/RegionEnd, rewrites Call →
                     CallWithRegion targeting the cloned variant by name.
                     Also co-promotes allocations reachable only through the
                     returned container (e.g. the inner coordinate vectors of
                     `neighbours`), guarded by a caller-side check that the
                     result is never element-extracted (first/nth/get/peek) or
                     passed to an opaque call
tests/
  capture_minimization.rs — closure-capture set regression tests
  core_shadowing.rs       — call-position core resolution: locals, namespace
                            shadows and qualified symbols (issue #337)
  escape_regression.rs    — escape-analysis regression tests
  fnref_verify.rs         — references stay valid across nested and sibling
                            stage-4 specialisations; dangling targets rejected
  numeric_literals.rs     — numeric-literal lowering regression tests
```

---

## Public API

### Core types

```rust
pub struct VarId(pub u32);
pub struct BlockId(pub u32);

/// Machine representation of an IR var (lives here so IrFunction can carry
/// static seeds from `^long`/`^double` type hints; re-exported by
/// cljrs_compiler::typeinfer).  `LongArray`/`DoubleArray` are boxed array
/// pointers with a known element type (from `^longs`/`^doubles`), enabling
/// unboxed `aget`/`aset`.
pub enum Repr { Boxed, Long, Double, Bool, LongArray, DoubleArray }

pub struct IrFunction {
    pub name: Option<Arc<str>>,
    pub params: Vec<(Arc<str>, VarId)>,
    pub blocks: Vec<Block>,
    pub next_var: u32,
    pub next_block: u32,
    pub span: Option<Span>,
    pub subfunctions: Vec<IrFunction>,
    /// Whether this function was declared `^:async`.
    /// Async IR functions fall back to the tree-walker, which runs their body
    /// on a fiber (native) or `eval_async` (wasm32). Phase H is closed.
    pub is_async: bool,
    /// Static per-parameter repr seeds from `^long`/`^double` hints (positional
    /// with `params`).  Empty ⇒ no hints.  Preferred over profiled specs.
    pub seed_reprs: Vec<Repr>,
    /// Static repr seeds for `let`/`loop`-bound locals, keyed by VarId.
    pub local_seed_reprs: Vec<(VarId, Repr)>,
}

impl IrFunction {
    /// True for region-parameterised variants (entry block binds RegionParam):
    /// compiled code receives the caller's region as a hidden trailing param.
    pub fn takes_region_param(&self) -> bool;
    /// Compiled-signature param count: params.len() + the hidden region param.
    pub fn abi_param_count(&self) -> usize;
    /// Widest signature the runtime would call by argument count if this
    /// function were compiled: max(params.len(), max_closure_arity()).
    pub fn max_dispatch_arity(&self) -> usize;
    /// Widest captures + params + rest of any closure created here or in a
    /// subfunction.
    pub fn max_closure_arity(&self) -> usize;
}

impl ClosureTemplate {
    /// Widest captures + params + rest over the closure's arities.
    pub fn max_native_arity(&self, ncaptures: usize) -> Option<usize>;
}

/// The most physical arguments native code can be called with by argument
/// count.  Wider functions stay on the IR tier; AOT rejects them.
pub const MAX_NATIVE_ARITY: usize = 64;

pub struct Block {
    pub id: BlockId,
    pub phis: Vec<Inst>,
    pub insts: Vec<Inst>,
    pub terminator: Terminator,
}
```

### Instructions (`Inst`)

Versioned symbols need no dedicated instruction: the `@<sha>` suffix rides in
the `LoadGlobal` name string, and lowering inside a versioned namespace
(`"base@sha"`) rewrites base-qualified self-references (`base/x`) to the
versioned namespace (see `split_sym` in `lower/anf.rs`).

Reader metadata needs no dedicated instruction either.  `^m form` lowers to
`meta` → `merge` → `with-meta` on `clojure.core`, through the ordinary
`LoadGlobal` + `Call` path every backend already supports; merging rather than
replacing is what keeps both layers of a stacked `^:a ^:b [1]` alive with the
outer one winning.  Because the three are resolved as vars at run time,
redefining `clojure.core/meta`, `merge` or `with-meta` changes what an
annotation does in lowered code but not in the tree-walker, which attaches
natively; that is accepted as the cost of needing no new instruction.  The attach is emitted only when
`Form::takes_runtime_meta` (in `cljrs-reader`) holds — a collection literal
(`()` included) or a function — which is the same predicate the tree-walker consults, so `meta`
cannot answer one way interpreted and another once promoted.  Everywhere else
the annotation is a compile-time hint: it is dropped, and not evaluated, so
`(f ^long n)` costs nothing.  An anonymous async fn — `^:async (fn …)` or
`(fn ^:async […] …)` or `(fn name ^:async […] …)`, per `Form::is_async_fn_form` — is refused with
`UnsupportedForm`: a lowered closure is a plain `NativeFunction` (or native
closure) that the async runtime cannot dispatch, so lowering it would make
calling it synchronous once the enclosing body was promoted.  The body stays on
the tree-walker, which builds a real async fn and attaches `{:async true}`.

Method interop needs no dedicated instruction either: `(.method target args…)`
lowers to `CallDirect(dst, ".method", [target, args…])` — the leading dot in
the name is the marker.  The IR interpreter routes these to the tree-walker's
`dispatch_method`; Cranelift/wasm codegen reject the unknown name, so
interop-bearing functions decline JIT compilation instead of miscompiling to
a nil call.  `(var sym)` lowers to `LoadVar` exactly like the `#'sym` reader
form.  Interpreter-only forms with no IR equivalent are **rejected**
(`LowerError::UnsupportedForm`) so the function stays at tree-walk — lowering
them as generic calls would resolve their clojure.core stub vars, which
return nil and silently corrupt the promoted function.  Two rejection sources:
`defn-` and bare `.` are named in `anf.rs` itself; the datatype, protocol and
multimethod family comes from `dispatch_family::DISPATCH_FAMILY`, which is
also what the AOT compiler reads, so the two passes cannot drift apart.  That
list holds the surface names as well as the `*` primitives they expand to —
lowering runs on the EXPANDED body, so `deftype*` is the name that actually
has to be there, while a pre-expansion caller only ever sees `deftype`.

`set!` lowers to `SetBang` only for a global var target.  A `deftype` mutable
field write — `(set! (.-field inst) v)`, or the bare `(set! field v)` inside a
method body, where the field is bound as a `let*` local — is likewise
**rejected**, because the `LoadVar`/`SetBang` pair would target a global var
of that name rather than the instance's interior-mutable cell: the write would
be lost and a stray var defined.  The method tree-walks instead, where
`eval_set_bang` updates the cell.

`Const`, `LoadLocal`, `LoadGlobal`, `LoadVar`, `AllocVector`, `AllocMap`,
`AllocSet`, `AllocList`, `AllocCons`, `AllocClosure`, `CallKnown`, `Call`,
`CallDirect`, `Deref`, `DefVar`, `SetBang`, `Throw`, `Phi`, `Recur`,
`SourceLoc`, `RegionStart`, `RegionAlloc`, `RegionEnd`, `RegionParam`,
`CallWithRegion`

`DefVar` serves two purposes. In the namespace of the code it is a `def`. In the
reserved namespace `LOCAL_CELL_NS` it creates a cell that no namespace holds,
through which a named `fn` or a `letfn` function calls itself.

**Async instructions** (Phase H):

- `Await { src, dst }` — yield point inside `^:async` fn; `dst` receives the
  resolved `Future`/`Promise` value.  The IR interpreter derefs, which parks
  on a fiber.
- `Spawn { fn_reg, args, dst }` — spawn an `^:async` call as a LocalSet task;
  `dst` receives a `Value::Future` immediately.
- `ChanTake { chan, dst }` — async take from a channel; parks until a value is
  available.
- `ChanPut { chan, val }` — async put into a channel; parks if the buffer is
  full (no result value).

### Terminators

`Jump`, `Branch`, `Return`, `RecurJump`, `Unreachable`

### Known functions (`KnownFn`)

160+ built-in function identifiers with effect classification (`Effect`):
`Pure`, `Alloc`, `HeapRead`, `HeapWrite`, `IO`, `UnknownCall`.

The promoting integer arithmetic `Add`/`Sub`/`Mul` returns BigInt on Long
overflow at every tier. `UncheckedAdd`/`UncheckedSub`/`UncheckedMul` are the
wrapping counterparts (the `unchecked-*` family, plus `unchecked-inc`/`-dec`/
`-negate` which lower to them). `inc`/`dec` lower to promoting `Add`/`Sub`.

`Div` uses the core `/` builtin. For integer operands, the builtin returns
an integer or an exact Ratio and throws on a zero divisor. Native code can
emit IEEE 754 division for two unboxed doubles. Variadic `/` uses a single
builtin call. The builtin chooses the numeric type from all operands
before it divides.

`CaseEq` is type-strict equality used by the `case` macro (`case=` builtin).
Like Clojure's JVM semantics, `Long` and `BigInt` are interchangeable but mixed
numeric types (`Long` vs `Double`) are never equal.  Always infers `Repr::Bool`.

`Aget`/`Aset`/`Alength` are primitive array access.  On a `^longs`/`^doubles`
operand (`Repr::LongArray`/`DoubleArray`) with an unboxed index, codegen loads/
stores unboxed `i64`/`f64` elements; otherwise it uses a boxed bridge.  All
paths bounds-check and throw on out-of-range access.

`Nth` implements `(nth coll idx)` and throws for an out-of-bounds index.
For a `nil` collection and a valid index, it returns `nil`.
The lowerer emits `NthLenient` for sequential destructuring such as `[a b c]`.
It uses `(nth coll idx nil)` to bind missing positions to `nil`.

Native code uses `rt_nth_strict` for `Nth` and `rt_nth` for `NthLenient`.
The IR interpreter and native bridges share the core `nth` implementation.
Both bridges propagate errors from lazy sequences.
If a nonnegative Long index selects a vector element, the native bridge
can return the stored element directly.

`KwargsMap` is the other lowering-only variant, and like `NthLenient` it is
absent from `known.rs` so no user call site can reach it.  Both lowerers emit
it for a *map-shaped* rest pattern (`[& {:keys [a b]}]`), which does not
destructure the rest seq at all: the trailing arguments are first normalized
into the map Clojure's keyword-argument convention describes, and the pattern
is applied to that.  It compiles to the `rt_kwargs_map` bridge; the IR
interpreter and the tree-walker call the same `Value::from_kwargs_rest`, which
is the single definition of the convention (a lone argument passes through
verbatim, so `(f {:a 1})` keeps the caller's map and `(f)` binds `nil`; a
trailing map merges over the pairs before it and wins on a clash; a dangling
key raises).  Three copies of that rule disagreeing was issue #368.

Because the lone-argument case hands back an element of its input,
`KwargsMap` joins the element extractors that block deep region co-promotion
in `regionalize.rs` — its result can alias the rest seq's storage.

### `:or` destructuring defaults are eager

`destructure` expands a symbol carrying an `:or` entry to `(get m :k default)`,
and `get` is an ordinary function: its third argument is evaluated whether or
not the key is present.  `lower_with_default` therefore lowers the default into
the *current* block — straight-line and unconditional — and uses the `IsNil`
check only to select between the default and the looked-up value (an `IsNil`
branch over two empty arms, joined by a `Phi`).  Lowering the default into the
branch's `then` arm instead would fire a side-effecting or throwing default only
on a miss, diverging from the tree-walker (`cljrs-runtime`'s
`interp/destructure.rs`) — and, because a function tiers up partway through a
run, changing a program's behaviour mid-execution.  See issue #363; both tiers
are pinned by `cljrs-runtime/tests/destructure_or_default_eager.rs`.

Some `KnownFn` variants exist purely for analysis precision — the
codegen and IR interpreter dispatch them through the dynamic builtin
lookup like a regular `Call`, but the analyzer can use them to tighten
escape verdicts.  For example, `Empty?`, `Peek`, `Pop`, `Vec`,
`Mapcat`, `Repeatedly` carry no specialised codegen path; they're
recognised so that the escape analyzer can see through `(empty? coll)`
or `(pop coll)` instead of treating them as opaque `UnknownCall`s.

### Recur and escape analysis

`UseKind::Recur` is *not* treated as an unconditional escape.  When the
analyzer encounters a `Recur` use, it walks to the matching loop-header
`Phi` (positionally aligned with the `RecurJump`'s args) and continues
analysis from the phi's downstream uses.  This is sound because `recur`
is structural control flow — values rebind at the loop header without
leaving the function — and it's what allows a loop-local empty vector
to reach `NoEscape` and get promoted to a region.

### Element extraction aliases its source

`known_fn_arg_escapes` reports that `First`, `Nth`, `NthLenient`, and
`Peek` let arg 0 (the collection) escape into their return value.  This
is because the runtime bridges (`rt_first`/`rt_nth`/`rt_peek`) return an
*interior pointer* into the collection's storage rather than a freshly
boxed element — so the returned value shares the collection's lifetime.
If the extracted element escapes, the collection must be considered
escaping too; otherwise it could be region-promoted and freed while the
interior pointer is still live (use-after-free).  `Get` is exempt: its
bridge clones the value out, so its result does not alias the source.

### `apply` retains its argument seq

Every argument of `KnownFn::Apply` escapes: the callee receives the argument seq
itself as its rest parameter, and can keep any part of it.

### Region allocation

`RegionAllocKind`: `Vector`, `Map`, `Set`, `List`, `Cons`

### Closures

`ClosureTemplate`: static description of an `fn*` form (arity info, capture names).

### Core-name resolution

Inlining `(inc x)` into an add — or `(count c)` into `CallKnown(Count, …)` —
is only correct when that call site actually resolves to `clojure.core`.  Two
pieces decide that, and a call that fails either one is lowered as an ordinary
dynamic `Call`, which resolves per call exactly as the tree-walker does:

```rust
/// The bare clojure.core name `sym` denotes, or None.  Unqualified symbols and
/// `clojure.core/x` are candidates; `other.ns/count` is not core's `count`.
pub fn core_name(sym: &str) -> Option<&str>;

/// Names the lowering namespace does *not* resolve to clojure.core: its own
/// `def`s, names it `:refer`s from elsewhere, and names a `(:refer-clojure
/// ...)` clause keeps out of the automatic core refer.  Empty means "no
/// namespace information", i.e. assume core.
pub struct CoreShadows { /* … */ }
impl CoreShadows {
    pub fn none() -> Self;
    pub fn new(names: impl IntoIterator<Item = Arc<str>>) -> Self;
    pub fn contains(&self, name: &str) -> bool;
    pub fn union(&self, extra: impl IntoIterator<Item = Arc<str>>) -> Self;
    /// Attach the lowering namespace's alias table.  `alias/name` symbols are
    /// lowered to the namespace the alias stands for, because compiled code
    /// runs under its caller's namespace and cannot resolve them later.
    pub fn with_aliases(self, aliases: impl IntoIterator<Item = (Arc<str>, Arc<str>)>) -> Self;
    pub fn resolve_alias(&self, alias: &str) -> Option<&Arc<str>>;
}

/// Lower with a namespace's shadows supplied.  The other entry points lower
/// with `CoreShadows::none()`; callers holding an environment should build a
/// real one (`cljrs_runtime::tiered::lower::core_shadows_for`).
pub fn lower_fn_body_shadowed(
    name: Option<&str>,
    ns: &str,
    params: &[Arc<str>],
    destructures: &[(usize, Form)],
    body: &[Form],
    is_async: bool,
    shadows: &CoreShadows,
) -> Result<IrFunction, LowerError>;

/// As above, plus the index of a rest parameter whose pattern is map-shaped.
/// That slot gets a `KnownFn::KwargsMap` call in front of its destructuring
/// prologue, so the pattern is applied to the normalized map rather than to
/// the raw rest seq (issue #368).
pub fn lower_fn_body_shadowed_kwargs(
    name: Option<&str>,
    ns: &str,
    params: &[Arc<str>],
    destructures: &[(usize, Form)],
    kwargs_rest_index: Option<usize>,
    body: &[Form],
    is_async: bool,
    shadows: &CoreShadows,
) -> Result<IrFunction, LowerError>;
```

Lexical bindings are handled by the lowerer itself: `LowerCtx::core_call_name`
consults `lookup_local` first, so a `let`-bound or parameter `inc` is a call to
that binding.  Names the unit being lowered binds are folded into the shadow
set up front (`collect_defined_names`, over `DEF_HEADS` plus `declare`),
because AOT compiles a whole file without evaluating its `def`s — the
environment cannot report them yet.  See issue #337.

### Optimization pipeline (re-exported from `lower::`)

```rust
/// Inline small, non-capturing callees into their call sites, then promote
/// non-escaping allocations to region (bump) allocation.
pub fn optimize(ir: IrFunction) -> IrFunction;

/// Like `optimize`, but makes previously-lowered defns from other lowering
/// units visible to escape analysis and stage-4 promotion (the script/REPL
/// counterpart of AOT's whole-program tree; supplied by cljrs-runtime's `tiered` defn
/// registry).  Returns the (ns, name) set of externals actually consulted —
/// the caller must invalidate this lowering when any of them is redefined.
pub fn optimize_with_externals(
    ir: IrFunction,
    externals: &[ExternalDefn],
) -> (IrFunction, HashSet<(Arc<str>, Arc<str>)>);

/// One registered cross-unit defn: per-arity registry names (process-unique,
/// never emitted as symbols), callable param counts, variadic flags, and the
/// lowered IR.
pub struct ExternalDefn { pub ns, pub name, pub arity_fn_names,
                          pub param_counts, pub is_variadic, pub arity_irs }

/// Run only the inlining pass (before escape analysis).
pub fn inline(ir: IrFunction) -> IrFunction;
```

Inlining is deliberately *not* externals-aware: splicing another unit's body
into the caller would carry the same redefinition-staleness obligations for a
much larger set of call shapes.

**Pipeline order** inside `optimize`:
1. **Inlining** (`lower::inline`) — resolves `Call` sites whose callee is a
   small, non-capturing, non-variadic `defn` in the same compilation unit and
   splices the callee body into the caller.  Runs up to 8 rounds per function,
   bottom-up.  Threshold: ≤ 20 instructions across all callee blocks.
2. **Escape analysis** (`lower::escape`) — two-pass analysis.  Pass 1
   classifies each allocation as `NoEscape`, `ArgEscape`, `Returns`, or
   `Escapes` (inter-procedural via `EscapeContext`).  Pass 2 (stage-3
   caller-context propagation) identifies callee allocations that are
   transitively `NoEscape` at a specific call site and records them in
   `AnalysisResult::cross_fn_no_escape`, keyed by callee arity-fn-name.
3. **Region promotion** (`lower::optimize`) — rewrites `NoEscape` allocations
   to `RegionStart` / `RegionAlloc` / `RegionEnd` over the minimal CFG
   subgraph that covers the allocation and all its uses.  The scope is
   placed by `plan_region_scope` (shared with stage 4): `RegionStart` goes
   immediately before the defining instruction (when it is in the dominator
   LCA block) and `RegionEnd` right after the last instruction of the
   post-dominator LCA block that touches the value.  Because compiled code
   boxes every collection produced while a region is open into that region
   (`box_coll_val` in `cljrs-compiler`'s rt_abi), the scope is refused when
   any non-scalar value produced inside it is used after it closes, when it
   would interleave with another region, or when an exit path would skip
   its `RegionEnd` (#501).  The whole-body region given to a scalar-returning
   function is limited to bodies with bounded work (no loops, no calls, no
   known functions that run user code): helpers and callees allocate into
   any open region, so around a `-main` it would retain everything.
4. **Cross-function region promotion** (`lower::regionalize`) — for `Call`
   sites whose result is `NoEscape` and whose callee captures nothing and has
   `Returns`-tagged allocations, clones a region-parameterised variant of the callee
   (`<orig>__rgN`) where those allocations become `RegionAlloc` and the entry
   block carries a `RegionParam` binding.  The call site is rewritten to
   `CallWithRegion(dst, target_name, args, region)` — carrying the handle of
   the `RegionStart` the rewrite inserts — and bracketed by
   `RegionStart`/`RegionEnd` over the dom/postdom-LCA scope of `dst`'s uses,
   placed and validated by the same `plan_region_scope` as stage 3.
   In compiled code the region travels as a **hidden trailing argument**
   (`IrFunction::abi_param_count` = `params.len() + 1` for such variants;
   `takes_region_param()` detects them), so the callee bump-allocates
   directly into the caller's region without a thread-local lookup; the IR
   interpreter threads the same handle through its per-frame handle map.
   Variants are attached as subfunctions of the calling function so both the
   IR interpreter and codegen can resolve them by name.
   The clone also co-promotes allocations reachable *only* through the
   returned container (e.g. the eight inner `[r c]` vectors stored inside
   `neighbours`' result vector): their lifetime is bounded by the returned
   value, so they live in the same region.  This is gated by a caller-side
   check that the call result is never element-extracted (`first`/`nth`/
   `get`/`peek`) or passed to an opaque call, either of which could keep an
   inner pointer alive past `RegionEnd`.  Note: this sharpens the IR (and
   benefits the tree-walking interpreter, where `AllocVector` is not
   region-aware); the AOT backend already bump-allocates any collection
   built while a region scope is active, so the win there comes from region
   *scope* coverage rather than the per-allocation kind.

### Analysis (re-exported from `lower::`)

```rust
pub fn analyze(ir: &IrFunction, ctx: Option<&EscapeContext>) -> AnalysisResult;
pub fn make_analysis_context(ir: &IrFunction) -> EscapeContext;

pub enum EscapeState { NoEscape, ArgEscape, Returns, Escapes }
pub struct UseInfo { pub block: BlockId, pub kind: UseKind }
pub enum UseKind { Return, DefVar, SetBang, ClosureCapture, Throw,
                   StoredInHeap, Recur, KnownCallArg{..}, UnknownCallArg{..},
                   PhiInput, BranchCond, Deref, CallCallee }
pub struct AnalysisResult {
    pub states:            HashMap<VarId, EscapeState>,
    // Stage-3: callee arity-fn-name → callee alloc VarIds that are
    // transitively NoEscape because the call result is NoEscape here.
    pub cross_fn_no_escape: HashMap<Arc<str>, HashSet<VarId>>,
    pub uses:              HashMap<VarId, Vec<UseInfo>>,
    pub alloc_blocks:      HashMap<VarId, BlockId>,
}
```

These are the same types the optimizer uses internally; they are exposed
publicly so downstream tooling (e.g. `cljrs ir viz`) can present
escape-analysis results without re-implementing the use-chain walk.

### OSR-entry construction (`osr` module, Phase 10.4)

```rust
/// Cap on OSR parameters (one per live-in value): `MAX_NATIVE_ARITY`.
pub const MAX_OSR_PARAMS: usize = MAX_NATIVE_ARITY;

pub struct OsrFunction {
    /// Entry block jumps to the loop header; loop state arrives as params.
    pub func: IrFunction,
    /// For each param (in order), the original VarId whose current value the
    /// interpreter must pass when transferring into the native frame.
    pub live_ins: Vec<VarId>,
}

/// Build the OSR-entry variant of `orig` for the loop header `header`
/// (a `RecurJump` target).  Keeps only blocks reachable from the header;
/// header φs get a new incoming edge from the fresh entry block fed by fresh
/// parameters (loop variables), other live-ins become parameters bound to
/// their original VarIds.  `RegionEnd`s whose `RegionStart` executed before
/// the loop (i.e. in the interpreter) are dropped — the interpreter frame
/// closes those regions after the transfer returns.  Errs (caller stays at
/// Tier 1) if the header is unknown or live-ins exceed MAX_OSR_PARAMS.
pub fn build_osr_function(orig: &IrFunction, header: BlockId) -> Result<OsrFunction, String>;
```

### Function references (`fnref` module)

```rust
pub enum FnRefKind { Definition, ClosureArity { index: usize }, CallWithRegion, CallDirect }

/// `.method` interop markers in `CallDirect` are not function references.
pub fn is_interop_marker(name: &str) -> bool;
/// Visit the reference uses in one instruction (exhaustive match, no `_` arm).
pub fn for_each_inst_fn_ref(inst: &Inst, f: impl FnMut(FnRefKind, &Arc<str>));
pub fn for_each_inst_fn_ref_mut(inst: &mut Inst, f: impl FnMut(FnRefKind, &mut Arc<str>));
/// Visit definitions (root included) and uses throughout a tree.
pub fn for_each_fn_ref(root: &IrFunction, f: &mut impl FnMut(&IrFunction, FnRefKind, &Arc<str>));
/// Rename definitions *and* uses together through `map`.
pub fn remap_fn_refs(root: &mut IrFunction, map: &HashMap<Arc<str>, Arc<str>>);
pub fn remap_fn_refs_with(root: &mut IrFunction, f: &mut impl FnMut(FnRefKind, &str) -> Option<Arc<str>>);
/// Names of every subfunction at any depth (root excluded).
pub fn subfunction_names(root: &IrFunction) -> Vec<Arc<str>>;
```

`ClosureTemplate::name` (the fn value's display name) and
`LoadGlobal`/`LoadVar`/`DefVar` names are deliberately *not* function
references.

### Function-reference verification (`verify` module)

```rust
pub struct FnRefError { pub function: String, pub location: Option<(BlockId, usize)>,
                        pub inst: Option<String>, pub problem: FnRefProblem }
pub enum FnRefProblem {
    DuplicateDefinition { name },
    Unresolved { kind, target },
    Incompatible { kind, target, reason },
    MalformedTemplate { reason },
}
/// All failures in the tree (not just the first).
pub fn verify_fn_refs(root: &IrFunction) -> Result<(), Vec<FnRefError>>;
pub fn format_errors(errors: &[FnRefError]) -> String;
/// `RegionParam` in the entry block ⇒ region-parameterised variant.
pub fn takes_region(f: &IrFunction) -> bool;
/// Debug checkpoint: `new(source, input)` then `after(pass, f)`; panics
/// naming the stage that broke a reference.
pub struct PassChecker;
```

Rules (mirroring the engines): named functions are unique across the tree
(codegen declares them all); `CallWithRegion` targets and `AllocClosure`
arity names resolve among the *direct* subfunctions of the containing fn
(the IR interpreter's rule); a `CallWithRegion` target takes the hidden
region param and matches the call's arity, and its region operand is a
`RegionStart`/`RegionParam` handle; a closure arity takes
`captures + fixed (+ rest)` params and no region; a `CallDirect` name not
defined in the tree is a legitimate external, otherwise it must match the
target's arity and must not target a region variant.

### Source mapping

ANF lowering emits `Inst::SourceLoc(span)` markers at the head of each
form's lowering, deduplicated per `(file, line)` within a basic block.
`SourceLoc` has no `dst` and `Effect::Pure`, so it is invisible to the
optimizer and codegen — it exists for downstream tooling only.

---

## Dependencies

| Crate | Role |
|-------|------|
| `cljrs-types` (workspace) | `Span` type for source locations |
