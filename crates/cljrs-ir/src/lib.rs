//! Intermediate representation for clojurust program analysis and optimization.
//!
//! The IR is a control-flow graph of basic blocks containing instructions in
//! A-normal form (all sub-expressions bound to named temporaries). It supports
//! SSA construction via phi nodes at join points.
//!
//! The IR serves multiple purposes:
//! 1. **Escape analysis** and optimization hints
//! 2. **IR interpreter** (Tier 1 execution)
//! 3. **Cranelift-based JIT/AOT code generation** (Tier 2 execution)

#![allow(clippy::result_large_err)]

pub mod fnref;
pub mod liveness;
pub mod lower;
pub mod osr;
pub mod verify;

use cljrs_types::error::CljxError::SerializationError;
use cljrs_types::error::CljxResult;
use cljrs_types::span::Span;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::fmt::Display;
use std::sync::Arc;

// Display helpers

thread_local! {
    static INDENT: RefCell<i16> = const { RefCell::new(0) }
}

fn indent() -> String {
    INDENT.with(|indent| (0..*indent.borrow()).map(|_| " ").collect())
}

fn indent_inc() {
    INDENT.with(|indent| *indent.borrow_mut() += 2);
}

fn indent_dec() {
    INDENT.with(|indent| *indent.borrow_mut() -= 2);
}

// ── Native ABI limit ─────────────────────────────────────────────────────────

/// The most physical arguments native code can be called with by argument
/// count (`cljrs_runtime::tiered::jit_state::dispatch_jit_call`).  A rest
/// parameter is one argument, and a closure's captures are arguments too.
/// Functions that would need more stay on the IR tier; AOT rejects them.
pub const MAX_NATIVE_ARITY: usize = 64;

// ── Variable IDs ─────────────────────────────────────────────────────────────

/// A unique variable identifier within an IR function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VarId(pub u32);

impl Display for VarId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}", self.0)
    }
}

/// Machine representation of an IR variable in compiled code.
///
/// Lives here (rather than in `cljrs-compiler`) so the IR layer can carry
/// static representation seeds (`IrFunction::seed_reprs`, from `^long`/`^double`
/// type hints) that both the type-inference pass and codegen consume.
/// `cljrs_compiler::typeinfer` re-exports this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Repr {
    /// `*const Value` — the default, universal representation.
    Boxed,
    /// Raw `i64` (a `Value::Long` payload).
    Long,
    /// Raw `f64` (a `Value::Double` payload).
    Double,
    /// Raw `i8` (0 or 1, a `Value::Bool` payload).
    Bool,
    /// A `Value::LongArray` (`^longs`).  The array value itself is still a boxed
    /// `*const Value`; this repr records the element type so `aget`/`aset` on it
    /// load/store unboxed `i64` elements.
    LongArray,
    /// A `Value::DoubleArray` (`^doubles`); unboxed `f64` elements.
    DoubleArray,
}

impl Repr {
    /// For an array repr, the element scalar repr (`LongArray` → `Long`,
    /// `DoubleArray` → `Double`); `None` for scalar/boxed reprs.
    pub fn array_element(self) -> Option<Repr> {
        match self {
            Repr::LongArray => Some(Repr::Long),
            Repr::DoubleArray => Some(Repr::Double),
            _ => None,
        }
    }
}

/// A basic block identifier within an IR function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlockId(pub u32);

impl fmt::Display for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bb{}", self.0)
    }
}

// ── Known functions ──────────────────────────────────────────────────────────

/// Built-in functions the IR knows about for precise effect tracking.
///
/// When the IR can identify a call target as a known function, it uses this
/// enum instead of a generic `Call` — enabling escape analysis to reason
/// precisely about argument flow and allocation behavior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum KnownFn {
    // Collection constructors
    Vector,
    HashMap,
    HashSet,
    List,

    // Collection operations (return new persistent collection)
    Assoc,
    Dissoc,
    Conj,
    Disj,
    Get,
    Nth,
    /// `nth` with Clojure sequential-destructuring semantics: an out-of-bounds
    /// index yields `nil` instead of throwing (i.e. `(nth coll idx nil)`).
    /// Emitted only by destructuring lowering; user-level `(nth v i)` stays
    /// [`KnownFn::Nth`], which throws on out-of-bounds.
    NthLenient,
    /// Convert a variadic argument seq to the map consumed by a map-shaped
    /// rest destructuring pattern.
    KwargsMap,
    Count,
    Contains,

    // Transient operations
    Transient,
    AssocBang,
    ConjBang,
    PersistentBang,

    // Sequence operations
    First,
    Rest,
    Next,
    Cons,
    Seq,
    LazySeq,
    Peek,
    Pop,
    Vec,

    // Arithmetic (pure; overflowing Long operations may allocate a BigInt)
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Mod,

    // Unchecked integer arithmetic — wraps on overflow instead of promoting.
    UncheckedAdd,
    UncheckedSub,
    UncheckedMul,

    // Primitive array access: `(aget arr i)`, `(aset arr i v)`, `(alength arr)`.
    // On a known `LongArray`/`DoubleArray` repr, codegen loads/stores unboxed
    // elements; otherwise it falls back to a boxed runtime bridge.
    Aget,
    Aset,
    Alength,

    // Comparison (pure)
    Eq,
    Lt,
    Gt,
    Lte,
    Gte,
    /// Type-strict equality used by the `case` macro (`case=` builtin).
    /// Unlike `=`, mixed numeric types (Long vs Double) are never equal.
    CaseEq,

    // Type checks (pure)
    IsNil,
    IsSeq,
    IsVector,
    IsMap,
    IsEmpty,

    // String
    Str,

    // Identity / deref
    Deref,
    Identical,

    // I/O and side effects
    Println,
    Pr,

    // Atom operations
    AtomDeref,
    AtomReset,
    AtomSwap,

    // Apply
    Apply,

    // Higher-order functions
    Reduce2,
    Reduce3,
    Map,
    Filter,
    Mapv,
    Filterv,
    Mapcat,
    Some,
    Every,
    Into,
    Into3,
    Repeatedly,

    // More HOFs
    GroupBy,
    Partition2,
    Partition3,
    Partition4,
    Frequencies,
    Keep,
    Remove,
    MapIndexed,
    Zipmap,
    Juxt,
    Comp,
    Partial,
    Complement,

    // Sequence operations
    Concat,
    Range1,
    Range2,
    Range3,
    Take,
    Drop,
    Reverse,
    Sort,
    SortBy,

    // Collection operations
    Keys,
    Vals,
    Merge,
    Update,
    GetIn,
    AssocIn,

    // Type predicates
    IsNumber,
    IsString,
    IsKeyword,
    IsSymbol,
    IsBool,
    IsInt,

    // Additional I/O
    Prn,
    Print,

    // Atom construction
    Atom,

    // Exception handling
    TryCatchFinally,

    // Dynamic binding
    SetBangVar,
    WithBindings,

    // Output capture
    WithOutStr,

    // Fused eager consumers (synthesized by the optimizer, never parsed from
    // source).  `CountFilter(pred, coll)` == `(count (filter pred coll))` but
    // iterates and counts without materializing the intermediate lazy seq,
    // avoiding both the interpreted lazy-seq fallback and its per-element heap
    // allocations.
    CountFilter,
    /// `IntoFilter(to, pred, coll)` == `(into to (filter pred coll))` and
    /// `IntoMapcat(to, f, coll)` == `(into to (mapcat f coll))`, built eagerly
    /// in compiled Rust — no intermediate lazy seq, no interpreted realization.
    IntoFilter,
    IntoMapcat,
    /// `IntoMap(to, f, coll)` == `(into to (map f coll))`, built eagerly in
    /// compiled Rust.  Because the minimal `for` macro expands to `map`, this
    /// also fuses `(into to (for [x coll] body))`.  Unlike the other fused
    /// consumers it realizes lazy `coll` sources (e.g. `range`) natively so the
    /// common `(into {} (for [i (range n)] …))` map-comprehension idiom avoids
    /// the interpreter entirely.
    IntoMap,
}

// ── Effect metadata ──────────────────────────────────────────────────────────

/// Effect classification for IR instructions.
///
/// Used by escape analysis and optimization passes to reason about what
/// side effects an instruction may have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// No observable side effects; result depends only on inputs.
    Pure,
    /// Allocates a new heap object (GC or region).
    Alloc,
    /// Reads from a heap object (may observe mutations).
    HeapRead,
    /// Writes to a heap object (atoms, volatiles, vars).
    HeapWrite,
    /// Performs I/O.
    IO,
    /// Calls an unknown function — must assume any effect.
    UnknownCall,
}

// ── Constant values ──────────────────────────────────────────────────────────

/// A constant value in the IR. Kept separate from `Value` to avoid requiring
/// GC allocation for IR analysis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Const {
    Nil,
    Bool(bool),
    Long(i64),
    Double(f64),
    Str(Arc<str>),
    /// Regex source, compiled when the constant is materialized.
    Regex(Arc<str>),
    /// Exact ratio spelling (`numerator/denominator`).
    Ratio(Arc<str>),
    /// Exact reader-normalized BigDecimal spelling.
    BigDecimal(Arc<str>),
    Keyword(Arc<str>),
    Symbol(Arc<str>),
    Char(char),
}

// ── Instructions ─────────────────────────────────────────────────────────────

/// The namespace of an [`Inst::DefVar`] that creates a local cell: a var that no
/// namespace holds, through which a named `fn` or a `letfn` function calls
/// itself. No namespace can have this name.
pub const LOCAL_CELL_NS: &str = "<local>";

/// An IR instruction. Each instruction produces at most one result (the `dst`
/// field in variants that have one).
///
/// Instructions are in A-normal form: all operands are `VarId` references to
/// previously computed values, never nested expressions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Inst {
    /// Load a constant value.
    Const(VarId, Const),

    /// Load a local variable by name (from the interpreter's Env).
    LoadLocal(VarId, Arc<str>),

    /// Load a global var by namespace-qualified name (returns the dereferenced value).
    LoadGlobal(VarId, Arc<str>, Arc<str>), // dst, ns, name

    /// Load a global Var object (not its value) — for `set!` and `binding`.
    LoadVar(VarId, Arc<str>, Arc<str>), // dst, ns, name

    /// Allocate a vector from elements.
    AllocVector(VarId, Vec<VarId>),

    /// Allocate a map from key-value pairs.
    AllocMap(VarId, Vec<(VarId, VarId)>),

    /// Allocate a set from elements.
    AllocSet(VarId, Vec<VarId>),

    /// Allocate a list from elements.
    AllocList(VarId, Vec<VarId>),

    /// Allocate a cons cell.
    AllocCons(VarId, VarId, VarId), // dst, head, tail

    /// Allocate a closure, capturing the given variables.
    AllocClosure(VarId, ClosureTemplate, Vec<VarId>),

    /// Call a known built-in function.
    CallKnown(VarId, KnownFn, Vec<VarId>),

    /// Call an unknown function value.
    Call(VarId, VarId, Vec<VarId>), // dst, callee, args

    /// Call a compiled function directly by name (bypasses dynamic dispatch).
    /// Generated by the direct-call optimization pass when a defn in the same
    /// compilation unit is called with a matching arity.
    ///
    /// A name starting with `.` is a method-interop marker, not a function
    /// name: `(.method target args…)` lowers to
    /// `CallDirect(dst, ".method", [target, args…])`.  The IR interpreter
    /// routes these to the tree-walker's method dispatch; native codegen
    /// rejects the unknown name, so interop-bearing functions decline JIT
    /// compilation instead of miscompiling.
    CallDirect(VarId, Arc<str>, Vec<VarId>), // dst, compiled_fn_name, args

    /// Dereference (@ operator).
    Deref(VarId, VarId),

    /// Store to a var's root binding (`def`), or create a local cell when the
    /// namespace is [`LOCAL_CELL_NS`].
    DefVar(VarId, Arc<str>, Arc<str>, VarId), // dst(=var), ns, name, value

    /// `set!` on a var.
    SetBang(VarId, VarId), // var, value

    /// Throw an exception.
    Throw(VarId),

    /// SSA phi node — value depends on which predecessor block we came from.
    Phi(VarId, Vec<(BlockId, VarId)>),

    /// Recur with new values (in a loop context).
    Recur(Vec<VarId>),

    /// No-op marker with a source span (for debugging / source mapping).
    SourceLoc(Span),

    // ── Region allocation nodes ─────────────────────────────────────────
    /// Begin a region scope.  The `VarId` identifies the region handle,
    /// used by subsequent `RegionAlloc` instructions.  Paired with
    /// `RegionEnd`.
    RegionStart(VarId),

    /// Allocate an object in a region instead of the GC heap.
    /// `(dst, region_handle, alloc_kind, operands)`.
    ///
    /// `alloc_kind` mirrors the collection `Alloc*` instructions but
    /// produces region-backed `GcPtr`s.
    RegionAlloc(VarId, VarId, RegionAllocKind, Vec<VarId>),

    /// End a region scope — all region-allocated objects are freed.
    /// The `VarId` is the region handle from `RegionStart`.
    RegionEnd(VarId),

    /// Bind a VarId to the region handle inherited from the caller.
    ///
    /// Emitted at the entry block of a region-parameterised callee variant
    /// (produced by stage 4 of the escape-optimisation pipeline).  The bound
    /// VarId is referenced as the `region` operand of subsequent
    /// `RegionAlloc` instructions in the callee body.
    ///
    /// In compiled (AOT/JIT) code the region arrives as a hidden trailing
    /// function parameter — the caller's `CallWithRegion` passes its region
    /// handle, and the callee bump-allocates into it directly.  The IR
    /// interpreter instead binds this to nil and inherits the region via the
    /// thread-local region stack.
    RegionParam(VarId),

    /// Direct call to a region-parameterised callee variant.
    ///
    /// `(dst, target_name, args, region)` — semantically identical to
    /// `CallDirect`, but the call site has wrapped itself in
    /// `RegionStart`/`RegionEnd` and passes its region handle (the
    /// `RegionStart` dst) so the callee's `RegionAlloc` instructions can
    /// allocate into the caller's region.  In compiled code the region is
    /// threaded as a hidden trailing argument (bound to the callee's
    /// `RegionParam`); the IR interpreter relies on the thread-local region
    /// stack instead.  Generated by the stage-4 cross-function
    /// region-promotion pass.
    CallWithRegion(VarId, Arc<str>, Vec<VarId>, VarId),

    // ── Async instructions ───────────────────────────────────────────────
    /// Yield point: await a `Future`/`Promise` inside an `^:async` function.
    ///
    /// `(dst, src)` — `src` holds a `Value::Future`/`Value::Promise`; `dst`
    /// receives the resolved value.  In the IR interpreter this falls back to
    /// a blocking deref; in `eval_async` it cooperatively yields.
    Await { src: VarId, dst: VarId },

    /// Spawn an `^:async` function body as a `LocalSet` task.
    ///
    /// `(dst, fn_reg, args)` — calls `AsyncRuntime::spawn_async`; `dst`
    /// receives a `Value::Future` immediately.
    Spawn {
        fn_reg: VarId,
        args: Vec<VarId>,
        dst: VarId,
    },

    /// Take a value from a channel (async).
    ///
    /// `(dst, chan)` — parks the async task until a value is available; `dst`
    /// receives the value (or `nil` on a closed channel).
    ChanTake { chan: VarId, dst: VarId },

    /// Put a value into a channel (async).
    ///
    /// `(chan, val)` — parks if the buffer is full; returns when accepted.
    /// No result value.
    ChanPut { chan: VarId, val: VarId },

    // ── Async state-machine instructions (produced by `lower::async_lower`) ──
    //
    // These appear only in a *poll function* — the non-async `IrFunction`
    // (`is_async_poll_fn = true`) that `lower_async` produces from an `^:async`
    // body.  They reference the heap-allocated `CljxStateMachine` via the poll
    // function's hidden leading parameter (threaded like `RegionParam`), and
    // codegen lowers them to the `rt_state_*` / `rt_async_*` bridge calls.
    /// Save a live value into the state machine's slot array before suspending.
    ///
    /// `(slot, val)` — `slots[slot] = val`.  No result value.
    StateStore { slot: u32, val: VarId },

    /// Restore a live value from the state machine's slot array after a resume.
    ///
    /// `(dst, slot)` — `dst = slots[slot]`.
    StateLoad { dst: VarId, slot: u32 },

    /// Suspend the async task at a yield point (tail of a pre-suspend segment).
    ///
    /// `(kind, operands, next_state)` — registers `operands` with the state
    /// machine (an awaited future/promise for [`SuspendKind::Await`]; `[chan]`
    /// for [`SuspendKind::ChanTake`]; `[chan, val]` for
    /// [`SuspendKind::ChanPut`]; `[fn_reg, args…]` for
    /// [`SuspendKind::Spawn`]), records `next_state` as the resume point, and
    /// returns `Poll::Pending` to the executor.  This instruction returns from
    /// the poll function, so it is always the last instruction in its block.
    AsyncSuspend {
        kind: SuspendKind,
        operands: Vec<VarId>,
        next_state: u32,
    },

    /// Resume after a suspend (head of a resume block).
    ///
    /// `(dst, kind)` — checks the readiness of the value registered by the
    /// matching [`Inst::AsyncSuspend`]: if not ready, returns `Poll::Pending`
    /// (the executor re-polls, re-entering this block); if ready, `dst`
    /// receives the resolved value.  For [`SuspendKind::ChanPut`] there is no
    /// resolved value and `dst` receives `nil`.
    AsyncResume { dst: VarId, kind: SuspendKind },
}

/// The kind of yield point an [`Inst::AsyncSuspend`] represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SuspendKind {
    /// `(await x)` — suspend until a future/promise resolves.
    Await,
    /// Async take from a channel.
    ChanTake,
    /// Async put into a channel (the put value is `operand`'s companion; see
    /// lowering).  No resolved value.
    ChanPut,
    /// `(spawn ...)` immediately awaited — suspend on the spawned task.
    Spawn,
}

impl fmt::Display for SuspendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Await => write!(f, "await"),
            Self::ChanTake => write!(f, "chan_take"),
            Self::ChanPut => write!(f, "chan_put"),
            Self::Spawn => write!(f, "spawn"),
        }
    }
}

/// The kind of object allocated in a region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegionAllocKind {
    /// `[elem ...]` — vector from elements.
    Vector,
    /// `{k v ...}` — map from key-value pairs.
    Map,
    /// `#{elem ...}` — set from elements.
    Set,
    /// `(elem ...)` — list from elements.
    List,
    /// `(cons head tail)` — cons cell.
    Cons,
}

impl fmt::Display for RegionAllocKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Vector => write!(f, "vector"),
            Self::Map => write!(f, "map"),
            Self::Set => write!(f, "set"),
            Self::List => write!(f, "list"),
            Self::Cons => write!(f, "cons"),
        }
    }
}

/// Template for a closure — the static parts of an `fn*` form.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClosureTemplate {
    /// Function name (if named).
    pub name: Option<Arc<str>>,
    /// Compiled function names for each arity (indices match `param_counts`).
    pub arity_fn_names: Vec<Arc<str>>,
    /// Fixed parameter count for each arity (excludes rest param for variadic arities).
    pub param_counts: Vec<usize>,
    /// Whether each arity is variadic (has a `& rest` parameter).
    /// Variadic arities accept `param_counts[i]` or more arguments; extra args
    /// are packed into a list for the rest parameter.
    pub is_variadic: Vec<bool>,
    /// Names of the captured variables (in order).
    pub capture_names: Vec<Arc<str>>,
}

impl ClosureTemplate {
    /// The widest physical signature among this closure's arities when it
    /// captures `ncaptures` values: captures, fixed params and the rest list.
    pub fn max_native_arity(&self, ncaptures: usize) -> Option<usize> {
        self.param_counts
            .iter()
            .zip(&self.is_variadic)
            .map(|(&n, &variadic)| ncaptures + n + usize::from(variadic))
            .max()
    }
}

// ── Terminators ──────────────────────────────────────────────────────────────

/// A block terminator — controls flow between basic blocks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Terminator {
    /// Unconditional jump.
    Jump(BlockId),

    /// Conditional branch.
    Branch {
        cond: VarId,
        then_block: BlockId,
        else_block: BlockId,
    },

    /// Return a value from the function.
    Return(VarId),

    /// Recur (tail-call back to loop header).
    RecurJump { target: BlockId, args: Vec<VarId> },

    /// Unreachable (e.g., after a `throw`).
    Unreachable,
}

// ── Basic blocks and functions ───────────────────────────────────────────────

/// A basic block: a linear sequence of instructions followed by a terminator.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Block {
    pub id: BlockId,
    /// Phi nodes at the top of this block (only at join points).
    pub phis: Vec<Inst>,
    /// Non-phi instructions, in order.
    pub insts: Vec<Inst>,
    /// How this block transfers control.
    pub terminator: Terminator,
}

/// An IR function — the unit of analysis.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrFunction {
    /// Function name (for diagnostics).
    pub name: Option<Arc<str>>,
    /// Parameters (mapped to VarIds).
    pub params: Vec<(Arc<str>, VarId)>,
    /// All basic blocks. `blocks[0]` is the entry block.
    pub blocks: Vec<Block>,
    /// Next VarId to allocate.
    pub next_var: u32,
    /// Next BlockId to allocate.
    pub next_block: u32,
    /// Source span of the original function definition.
    pub span: Option<Span>,
    /// Nested function bodies (from `fn*` forms), each compiled separately.
    pub subfunctions: Vec<IrFunction>,
    /// Whether this function is `^:async` — contains yield points (`Await` instructions).
    /// Async IR functions fall back to tree-walking (`eval_async`) at runtime;
    /// the `lower::async_lower` pass rewrites them into a poll function (below).
    pub is_async: bool,
    /// Whether this function is a *poll function* produced by `lower::async_lower`
    /// — a non-async `IrFunction` whose entry block dispatches on a resume state
    /// and which references the `CljxStateMachine` via a hidden leading
    /// parameter.  Codegen emits the extra parameter and the state prologue when
    /// this is set, and dispatch drives it through the compiled state-machine
    /// path instead of `eval_async`.
    #[serde(default)]
    pub is_async_poll_fn: bool,
    /// State → resume-block map for a poll function (`is_async_poll_fn`).
    /// `async_resume_blocks[k]` is the block where the poll function resumes for
    /// state `k`; index 0 is the original entry block (state 0).  Codegen emits
    /// a `switch(state)` prologue over this table.  Empty for non-poll functions.
    #[serde(default)]
    pub async_resume_blocks: Vec<BlockId>,
    /// Static representation seeds for the parameters, positional with `params`,
    /// derived from `^long`/`^double`/… type hints (see `cljrs-value`'s
    /// `TypeHint`).  Empty means "no hints"; a `Repr::Boxed` entry means a param
    /// with no usable hint.  The type-inference pass (`cljrs_compiler::typeinfer`)
    /// prefers these over runtime-profiled specs and the JIT can skip its warmup
    /// when an arity is fully hinted.
    #[serde(default)]
    pub seed_reprs: Vec<Repr>,
    /// Static representation seeds for `let`/`loop`-bound locals, keyed by the
    /// local's `VarId` (assigned during lowering).  Seeded into type inference
    /// alongside `seed_reprs`.
    #[serde(default)]
    pub local_seed_reprs: Vec<(VarId, Repr)>,
}

impl IrFunction {
    /// Create a new empty IR function.
    pub fn new(name: Option<Arc<str>>, span: Option<Span>) -> Self {
        Self {
            name,
            params: Vec::new(),
            blocks: Vec::new(),
            next_var: 0,
            next_block: 0,
            span,
            subfunctions: Vec::new(),
            is_async: false,
            is_async_poll_fn: false,
            async_resume_blocks: Vec::new(),
            seed_reprs: Vec::new(),
            local_seed_reprs: Vec::new(),
        }
    }

    /// Allocate a fresh variable ID.
    pub fn fresh_var(&mut self) -> VarId {
        let id = VarId(self.next_var);
        self.next_var += 1;
        id
    }

    /// Whether this function is a region-parameterised variant — its entry
    /// block binds a [`Inst::RegionParam`], so compiled code receives the
    /// caller's region as a hidden trailing parameter.
    pub fn takes_region_param(&self) -> bool {
        self.blocks
            .first()
            .map(|entry| {
                entry
                    .insts
                    .iter()
                    .any(|i| matches!(i, Inst::RegionParam(_)))
            })
            .unwrap_or(false)
    }

    /// Number of parameters in the compiled (AOT/JIT) signature: the visible
    /// `params` plus the hidden region parameter for region-parameterised
    /// variants plus the hidden state-machine parameter for poll functions.
    ///
    /// Note: a poll function's *visible* params are not part of its compiled
    /// signature — they arrive materialised in `CljxStateMachine.slots` — so a
    /// poll function's ABI is `(state_ptr, out_ptr) -> i32` regardless of
    /// `params.len()`.  Callers that build the poll-function signature use the
    /// fixed `(state, out)` shape directly; this helper covers only the ordinary
    /// (non-poll) case.
    pub fn abi_param_count(&self) -> usize {
        self.params.len() + usize::from(self.takes_region_param())
    }

    /// The widest physical signature that compiling this function would have
    /// the runtime call by argument count: its own parameters, and
    /// [`Self::max_closure_arity`].  Above [`MAX_NATIVE_ARITY`] it must not be
    /// compiled.
    pub fn max_dispatch_arity(&self) -> usize {
        self.params.len().max(self.max_closure_arity())
    }

    /// The widest `captures + params + rest` signature of any closure this
    /// function or one of its subfunctions creates (0 if none).
    pub fn max_closure_arity(&self) -> usize {
        let own = self
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|inst| match inst {
                Inst::AllocClosure(_, template, captures) => {
                    template.max_native_arity(captures.len())
                }
                _ => None,
            });
        let nested = self.subfunctions.iter().map(Self::max_closure_arity);
        own.chain(nested).max().unwrap_or(0)
    }

    /// Whether this function compiles to the state-machine poll ABI
    /// (`extern "C" fn(*mut CljxStateMachine, *mut *const Value) -> i32`).
    pub fn takes_state_param(&self) -> bool {
        self.is_async_poll_fn
    }

    /// Allocate a fresh block ID.
    pub fn fresh_block(&mut self) -> BlockId {
        let id = BlockId(self.next_block);
        self.next_block += 1;
        id
    }

    /// Build a block index: `block_id.0` → index in `self.blocks`.
    ///
    /// If block IDs are dense and match array indices (the common case from
    /// the compiler), returns `None` — callers can use `block_id.0 as usize`
    /// directly.  Otherwise returns a lookup table.
    pub fn block_index(&self) -> Option<Vec<usize>> {
        // Check if block IDs are dense and sequential (0, 1, 2, ...).
        let is_identity = self
            .blocks
            .iter()
            .enumerate()
            .all(|(i, b)| b.id.0 as usize == i);
        if is_identity {
            return None; // Use block_id.0 directly as index.
        }
        // Sparse case: build a lookup table.
        let max_id = self.blocks.iter().map(|b| b.id.0).max().unwrap_or(0);
        let mut table = vec![0usize; max_id as usize + 1];
        for (i, b) in self.blocks.iter().enumerate() {
            table[b.id.0 as usize] = i;
        }
        Some(table)
    }

    pub fn serialize(&self) -> CljxResult<Vec<u8>> {
        postcard::to_allocvec(self).map_err(|e| SerializationError {
            message: e.to_string(),
        })
    }

    pub fn deserialize(bytes: &[u8]) -> CljxResult<Self> {
        postcard::from_bytes(bytes).map_err(|e| SerializationError {
            message: e.to_string(),
        })
    }
}

// ── IR Bundle ───────────────────────────────────────────────────────────────

/// A bundle of pre-lowered IR functions, keyed by a string identifier.
///
/// Used to serialize multiple functions (e.g. an entire namespace) into a
/// single blob that can be loaded at startup without running the Clojure
/// compiler.
#[derive(Debug, Serialize, Deserialize)]
pub struct IrBundle {
    /// Bundle entries keyed by identifier (typically `"ns/name:arity"` or
    /// the arity ID as a string).
    pub functions: HashMap<String, IrFunction>,
}

impl Display for IrBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IrBundle {\n")?;
        f.write_str("  functions: {\n")?;
        indent_inc();
        self.functions.iter().try_for_each(|(name, function)| {
            f.write_fmt(format_args!("  \"{}\": {}", name, function))?;
            Ok(())
        })?;
        indent_dec();
        f.write_str("  }\n")?;
        f.write_str("}\n")?;
        Ok(())
    }
}

impl IrBundle {
    pub fn new() -> Self {
        Self {
            functions: HashMap::new(),
        }
    }

    /// Insert a function into the bundle.
    pub fn insert(&mut self, key: String, func: IrFunction) {
        self.functions.insert(key, func);
    }

    /// Look up a function by key.
    pub fn get(&self, key: &str) -> Option<&IrFunction> {
        self.functions.get(key)
    }

    /// Number of functions in the bundle.
    pub fn len(&self) -> usize {
        self.functions.len()
    }

    /// Whether the bundle is empty.
    pub fn is_empty(&self) -> bool {
        self.functions.is_empty()
    }
}

impl Default for IrBundle {
    fn default() -> Self {
        Self::new()
    }
}

/// Serialize an [`IrBundle`] to bytes.
pub fn serialize_bundle(bundle: &IrBundle) -> CljxResult<Vec<u8>> {
    postcard::to_allocvec(bundle).map_err(|e| SerializationError {
        message: e.to_string(),
    })
}

/// Deserialize an [`IrBundle`] from bytes.
pub fn deserialize_bundle(bytes: &[u8]) -> CljxResult<IrBundle> {
    postcard::from_bytes(bytes).map_err(|e| SerializationError {
        message: e.to_string(),
    })
}

// ── Effect classification ────────────────────────────────────────────────────

impl Inst {
    /// Return the primary effect of this instruction.
    pub fn effect(&self) -> Effect {
        match self {
            Inst::Const(..) | Inst::LoadLocal(..) | Inst::Phi(..) | Inst::SourceLoc(..) => {
                Effect::Pure
            }
            Inst::LoadGlobal(..) | Inst::LoadVar(..) => Effect::HeapRead,
            Inst::AllocVector(..)
            | Inst::AllocMap(..)
            | Inst::AllocSet(..)
            | Inst::AllocList(..)
            | Inst::AllocCons(..)
            | Inst::AllocClosure(..) => Effect::Alloc,
            Inst::CallKnown(_, known, _) => known.effect(),
            Inst::Call(..) | Inst::CallDirect(..) => Effect::UnknownCall,
            Inst::Deref(..) => Effect::HeapRead,
            Inst::Await { .. } => Effect::UnknownCall,
            Inst::Spawn { .. } => Effect::UnknownCall,
            Inst::ChanTake { .. } => Effect::UnknownCall,
            Inst::ChanPut { .. } => Effect::HeapWrite,
            Inst::StateStore { .. } => Effect::HeapWrite,
            Inst::StateLoad { .. } => Effect::HeapRead,
            Inst::AsyncSuspend { .. } | Inst::AsyncResume { .. } => Effect::UnknownCall,
            Inst::DefVar(..) => Effect::HeapWrite,
            Inst::SetBang(..) => Effect::HeapWrite,
            Inst::Throw(..) => Effect::UnknownCall, // conservative
            Inst::Recur(..) => Effect::Pure,
            Inst::RegionStart(..) | Inst::RegionEnd(..) => Effect::Alloc,
            Inst::RegionAlloc(..) => Effect::Alloc,
            Inst::RegionParam(..) => Effect::Pure,
            Inst::CallWithRegion(..) => Effect::UnknownCall,
        }
    }

    /// Return the destination VarId, if this instruction produces one.
    pub fn dst(&self) -> Option<VarId> {
        match self {
            Inst::Const(v, _)
            | Inst::LoadLocal(v, _)
            | Inst::LoadGlobal(v, _, _)
            | Inst::LoadVar(v, _, _)
            | Inst::AllocVector(v, _)
            | Inst::AllocMap(v, _)
            | Inst::AllocSet(v, _)
            | Inst::AllocList(v, _)
            | Inst::AllocCons(v, _, _)
            | Inst::AllocClosure(v, _, _)
            | Inst::CallKnown(v, _, _)
            | Inst::Call(v, _, _)
            | Inst::CallDirect(v, _, _)
            | Inst::Deref(v, _)
            | Inst::DefVar(v, _, _, _)
            | Inst::Phi(v, _)
            | Inst::RegionStart(v)
            | Inst::RegionAlloc(v, _, _, _)
            | Inst::RegionParam(v)
            | Inst::CallWithRegion(v, _, _, _) => Some(*v),
            Inst::Await { dst, .. } => Some(*dst),
            Inst::Spawn { dst, .. } => Some(*dst),
            Inst::ChanTake { dst, .. } => Some(*dst),
            Inst::StateLoad { dst, .. } => Some(*dst),
            Inst::AsyncResume { dst, .. } => Some(*dst),
            Inst::SetBang(..)
            | Inst::Throw(..)
            | Inst::Recur(..)
            | Inst::SourceLoc(..)
            | Inst::RegionEnd(..)
            | Inst::ChanPut { .. }
            | Inst::StateStore { .. }
            | Inst::AsyncSuspend { .. } => None,
        }
    }

    /// Return all VarIds used (read) by this instruction.
    pub fn uses(&self) -> Vec<VarId> {
        match self {
            Inst::Const(..)
            | Inst::LoadLocal(..)
            | Inst::LoadGlobal(..)
            | Inst::LoadVar(..)
            | Inst::SourceLoc(..) => vec![],
            Inst::AllocVector(_, elems) | Inst::AllocSet(_, elems) | Inst::AllocList(_, elems) => {
                elems.clone()
            }
            Inst::AllocMap(_, pairs) => pairs.iter().flat_map(|(k, v)| [*k, *v]).collect(),
            Inst::AllocCons(_, h, t) => vec![*h, *t],
            Inst::AllocClosure(_, _, captures) => captures.clone(),
            Inst::CallKnown(_, _, args) => args.clone(),
            Inst::Call(_, callee, args) => {
                let mut v = vec![*callee];
                v.extend(args);
                v
            }
            Inst::CallDirect(_, _, args) => args.clone(),
            Inst::Deref(_, src) => vec![*src],
            Inst::DefVar(_, _, _, val) => vec![*val],
            Inst::SetBang(var, val) => vec![*var, *val],
            Inst::Throw(val) => vec![*val],
            Inst::Phi(_, entries) => entries.iter().map(|(_, v)| *v).collect(),
            Inst::Recur(args) => args.clone(),
            Inst::RegionStart(..) => vec![],
            Inst::RegionAlloc(_, region, _, operands) => {
                let mut v = vec![*region];
                v.extend(operands);
                v
            }
            Inst::RegionEnd(region) => vec![*region],
            Inst::RegionParam(..) => vec![],
            Inst::CallWithRegion(_, _, args, region) => {
                let mut v = args.clone();
                v.push(*region);
                v
            }
            Inst::Await { src, .. } => vec![*src],
            Inst::Spawn { fn_reg, args, .. } => {
                let mut v = vec![*fn_reg];
                v.extend(args);
                v
            }
            Inst::ChanTake { chan, .. } => vec![*chan],
            Inst::ChanPut { chan, val } => vec![*chan, *val],
            Inst::StateStore { val, .. } => vec![*val],
            Inst::StateLoad { .. } => vec![],
            Inst::AsyncSuspend { operands, .. } => operands.clone(),
            Inst::AsyncResume { .. } => vec![],
        }
    }
}

impl KnownFn {
    /// Return the effect of calling this known function.
    pub fn effect(&self) -> Effect {
        match self {
            // Pure functions — no side effects, no allocation (result is scalar or reuses input)
            KnownFn::Get
            | KnownFn::Count
            | KnownFn::Contains
            | KnownFn::First
            | KnownFn::Add
            | KnownFn::Sub
            | KnownFn::Mul
            | KnownFn::Rem
            | KnownFn::Mod
            | KnownFn::UncheckedAdd
            | KnownFn::UncheckedSub
            | KnownFn::UncheckedMul
            | KnownFn::Eq
            | KnownFn::Lt
            | KnownFn::Gt
            | KnownFn::Lte
            | KnownFn::Gte
            | KnownFn::CaseEq
            | KnownFn::IsNil
            | KnownFn::IsSeq
            | KnownFn::IsVector
            | KnownFn::IsMap
            | KnownFn::IsEmpty
            | KnownFn::Peek
            | KnownFn::Identical => Effect::Pure,

            // Division may allocate or throw. Both lookups can realize lazy
            // sequences, whose callbacks can have arbitrary effects or throw.
            KnownFn::Div | KnownFn::Nth | KnownFn::NthLenient => Effect::UnknownCall,

            // Allocating — return a new persistent collection
            KnownFn::Vector
            | KnownFn::HashMap
            | KnownFn::HashSet
            | KnownFn::List
            | KnownFn::KwargsMap
            | KnownFn::Assoc
            | KnownFn::Dissoc
            | KnownFn::Conj
            | KnownFn::Disj
            | KnownFn::Cons
            | KnownFn::Rest
            | KnownFn::Next
            | KnownFn::Seq
            | KnownFn::LazySeq
            | KnownFn::Pop
            | KnownFn::Vec
            | KnownFn::Str
            | KnownFn::Transient
            | KnownFn::PersistentBang => Effect::Alloc,

            // Transient mutation — heap write on the transient, but doesn't escape
            KnownFn::AssocBang | KnownFn::ConjBang => Effect::HeapWrite,

            // Deref reads from heap
            KnownFn::Deref | KnownFn::AtomDeref => Effect::HeapRead,

            // Primitive array access
            KnownFn::Aget | KnownFn::Alength => Effect::HeapRead,
            KnownFn::Aset => Effect::HeapWrite,

            // Atom mutation
            KnownFn::AtomReset | KnownFn::AtomSwap => Effect::HeapWrite,

            // I/O
            KnownFn::Println | KnownFn::Pr => Effect::IO,

            // Apply calls an unknown function
            KnownFn::Apply => Effect::UnknownCall,

            // Sequence operations (allocating)
            KnownFn::Concat
            | KnownFn::Range1
            | KnownFn::Range2
            | KnownFn::Range3
            | KnownFn::Take
            | KnownFn::Drop
            | KnownFn::Reverse => Effect::Alloc,

            // Sort calls comparator (unknown call)
            KnownFn::Sort | KnownFn::SortBy => Effect::UnknownCall,

            // Collection operations
            KnownFn::Keys | KnownFn::Vals => Effect::Alloc,
            KnownFn::Merge | KnownFn::Update | KnownFn::GetIn | KnownFn::AssocIn => Effect::Alloc,

            // Type predicates
            KnownFn::IsNumber
            | KnownFn::IsString
            | KnownFn::IsKeyword
            | KnownFn::IsSymbol
            | KnownFn::IsBool
            | KnownFn::IsInt => Effect::Pure,

            // Additional I/O
            KnownFn::Prn | KnownFn::Print => Effect::IO,

            // Atom construction
            KnownFn::Atom => Effect::Alloc,

            // More HOFs call unknown functions
            KnownFn::GroupBy
            | KnownFn::Partition2
            | KnownFn::Partition3
            | KnownFn::Partition4
            | KnownFn::Keep
            | KnownFn::Remove
            | KnownFn::MapIndexed => Effect::UnknownCall,

            // Function combinators (return new fns, call unknown fns)
            KnownFn::Juxt | KnownFn::Comp | KnownFn::Partial | KnownFn::Complement => {
                Effect::UnknownCall
            }

            // Pure collection ops
            KnownFn::Frequencies | KnownFn::Zipmap => Effect::Alloc,

            // HOFs call unknown functions
            KnownFn::Reduce2
            | KnownFn::Reduce3
            | KnownFn::Map
            | KnownFn::Filter
            | KnownFn::Mapv
            | KnownFn::Filterv
            | KnownFn::Mapcat
            | KnownFn::CountFilter
            | KnownFn::IntoFilter
            | KnownFn::IntoMapcat
            | KnownFn::IntoMap
            | KnownFn::Some
            | KnownFn::Every
            | KnownFn::Into
            | KnownFn::Into3
            | KnownFn::Repeatedly => Effect::UnknownCall,

            // Try/catch calls unknown closures
            KnownFn::TryCatchFinally => Effect::UnknownCall,

            // Dynamic binding
            KnownFn::SetBangVar => Effect::HeapWrite,
            KnownFn::WithBindings | KnownFn::WithOutStr => Effect::UnknownCall,
        }
    }
}

// ── Display for debugging ────────────────────────────────────────────────────

impl fmt::Display for IrFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{}{}fn {}({}):",
            indent(),
            if self.is_async { "async " } else { "" },
            self.name.as_deref().unwrap_or("<anon>"),
            self.params
                .iter()
                .map(|(name, id)| format!("{name}: {id}"))
                .collect::<Vec<_>>()
                .join(", ")
        )?;
        indent_inc();
        for block in &self.blocks {
            writeln!(f, "{}  {block}", indent())?;
        }
        indent_dec();
        Ok(())
    }
}

impl Display for Block {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{}{}:", self.id, indent())?;
        for phi in &self.phis {
            writeln!(f, "{}    {phi}", indent())?;
        }
        for inst in &self.insts {
            writeln!(f, "{}    {inst}", indent())?;
        }
        write!(f, "{}    {}", indent(), self.terminator)
    }
}

impl Display for Inst {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Inst::Const(dst, c) => write!(f, "{dst} = const {c:?}"),
            Inst::LoadLocal(dst, name) => write!(f, "{dst} = load_local {name:?}"),
            Inst::LoadGlobal(dst, ns, name) => write!(f, "{dst} = load_global {ns}/{name}"),
            Inst::LoadVar(dst, ns, name) => write!(f, "{dst} = load_var {ns}/{name}"),
            Inst::AllocVector(dst, elems) => write!(f, "{dst} = alloc_vec {elems:?}"),
            Inst::AllocMap(dst, pairs) => write!(f, "{dst} = alloc_map {pairs:?}"),
            Inst::AllocSet(dst, elems) => write!(f, "{dst} = alloc_set {elems:?}"),
            Inst::AllocList(dst, elems) => write!(f, "{dst} = alloc_list {elems:?}"),
            Inst::AllocCons(dst, h, t) => write!(f, "{dst} = cons {h} {t}"),
            Inst::AllocClosure(dst, tmpl, captures) => {
                write!(f, "{dst} = closure {:?} captures={captures:?}", tmpl.name)
            }
            Inst::CallKnown(dst, func, args) => write!(f, "{dst} = call_known {func:?} {args:?}"),
            Inst::Call(dst, callee, args) => write!(f, "{dst} = call {callee} {args:?}"),
            Inst::CallDirect(dst, name, args) => write!(f, "{dst} = call_direct {name} {args:?}"),
            Inst::Deref(dst, src) => write!(f, "{dst} = deref {src}"),
            Inst::DefVar(dst, ns, name, val) => write!(f, "{dst} = def {ns}/{name} {val}"),
            Inst::SetBang(var, val) => write!(f, "set! {var} {val}"),
            Inst::Throw(val) => write!(f, "throw {val}"),
            Inst::Phi(dst, entries) => write!(f, "{dst} = phi {entries:?}"),
            Inst::Recur(args) => write!(f, "recur {args:?}"),
            Inst::SourceLoc(span) => write!(f, "# {}:{}:{}", span.file, span.line, span.col),
            Inst::RegionStart(dst) => write!(f, "{dst} = region_start"),
            Inst::RegionAlloc(dst, region, kind, operands) => {
                write!(f, "{dst} = region_alloc {region} {kind} {operands:?}")
            }
            Inst::RegionEnd(region) => write!(f, "region_end {region}"),
            Inst::RegionParam(dst) => write!(f, "{dst} = region_param"),
            Inst::CallWithRegion(dst, name, args, region) => {
                write!(
                    f,
                    "{dst} = call_with_region {name} {args:?} region={region}"
                )
            }
            Inst::Await { src, dst } => write!(f, "{dst} = await {src}"),
            Inst::Spawn { fn_reg, args, dst } => {
                write!(f, "{dst} = spawn {fn_reg} {args:?}")
            }
            Inst::ChanTake { chan, dst } => write!(f, "{dst} = chan_take {chan}"),
            Inst::ChanPut { chan, val } => write!(f, "chan_put {chan} {val}"),
            Inst::StateStore { slot, val } => write!(f, "state_store [{slot}] {val}"),
            Inst::StateLoad { dst, slot } => write!(f, "{dst} = state_load [{slot}]"),
            Inst::AsyncSuspend {
                kind,
                operands,
                next_state,
            } => write!(f, "suspend.{kind} {operands:?} -> state {next_state}"),
            Inst::AsyncResume { dst, kind } => write!(f, "{dst} = resume.{kind}"),
        }
    }
}

impl fmt::Display for Terminator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Terminator::Jump(target) => write!(f, "jump {target}"),
            Terminator::Branch {
                cond,
                then_block,
                else_block,
            } => write!(f, "branch {cond} then={then_block} else={else_block}"),
            Terminator::Return(val) => write!(f, "return {val}"),
            Terminator::RecurJump { target, args } => {
                write!(f, "recur_jump {target} {args:?}")
            }
            Terminator::Unreachable => write!(f, "unreachable"),
        }
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a simple IR function for testing: one block that returns a constant.
    fn make_test_fn(name: &str, const_val: i64) -> IrFunction {
        let mut f = IrFunction::new(Some(Arc::from(name)), None);
        let dst = f.fresh_var();
        let block_id = f.fresh_block();
        f.blocks.push(Block {
            id: block_id,
            phis: vec![],
            insts: vec![Inst::Const(dst, Const::Long(const_val))],
            terminator: Terminator::Return(dst),
        });
        f
    }

    #[test]
    fn test_ir_function_serialize_roundtrip() {
        let f = make_test_fn("identity", 42);
        let bytes = f.serialize().unwrap();
        let f2 = IrFunction::deserialize(&bytes).unwrap();
        assert_eq!(f2.name.as_deref(), Some("identity"));
        assert_eq!(f2.blocks.len(), 1);
        assert_eq!(f2.next_var, 1);
        match &f2.blocks[0].insts[0] {
            Inst::Const(_, Const::Long(v)) => assert_eq!(*v, 42),
            other => panic!("expected Const(Long(42)), got {other:?}"),
        }
    }

    #[test]
    fn test_ir_function_with_closure_template() {
        let mut f = IrFunction::new(Some(Arc::from("outer")), None);
        let dst = f.fresh_var();
        let capture = f.fresh_var();
        let block_id = f.fresh_block();
        f.blocks.push(Block {
            id: block_id,
            phis: vec![],
            insts: vec![
                Inst::Const(capture, Const::Str(Arc::from("hello"))),
                Inst::AllocClosure(
                    dst,
                    ClosureTemplate {
                        name: Some(Arc::from("inner")),
                        arity_fn_names: vec![Arc::from("inner__0")],
                        param_counts: vec![1],
                        is_variadic: vec![false],
                        capture_names: vec![Arc::from("x")],
                    },
                    vec![capture],
                ),
            ],
            terminator: Terminator::Return(dst),
        });

        let bytes = f.serialize().unwrap();
        let f2 = IrFunction::deserialize(&bytes).unwrap();
        match &f2.blocks[0].insts[1] {
            Inst::AllocClosure(_, tmpl, captures) => {
                assert_eq!(tmpl.name.as_deref(), Some("inner"));
                assert_eq!(tmpl.param_counts, vec![1]);
                assert_eq!(tmpl.is_variadic, vec![false]);
                assert_eq!(captures.len(), 1);
            }
            other => panic!("expected AllocClosure, got {other:?}"),
        }
    }

    #[test]
    fn test_empty_bundle_roundtrip() {
        let bundle = IrBundle::new();
        assert!(bundle.is_empty());
        let bytes = serialize_bundle(&bundle).unwrap();
        let bundle2 = deserialize_bundle(&bytes).unwrap();
        assert!(bundle2.is_empty());
        assert_eq!(bundle2.len(), 0);
    }

    #[test]
    fn test_bundle_single_function() {
        let mut bundle = IrBundle::new();
        bundle.insert("clojure.core/inc:1".to_string(), make_test_fn("inc", 1));
        assert_eq!(bundle.len(), 1);

        let bytes = serialize_bundle(&bundle).unwrap();
        let bundle2 = deserialize_bundle(&bytes).unwrap();
        assert_eq!(bundle2.len(), 1);

        let f = bundle2.get("clojure.core/inc:1").unwrap();
        assert_eq!(f.name.as_deref(), Some("inc"));
    }

    #[test]
    fn test_bundle_multiple_functions() {
        let mut bundle = IrBundle::new();
        bundle.insert("clojure.core/inc:1".to_string(), make_test_fn("inc", 1));
        bundle.insert("clojure.core/dec:1".to_string(), make_test_fn("dec", -1));
        bundle.insert(
            "clojure.core/identity:1".to_string(),
            make_test_fn("identity", 0),
        );
        assert_eq!(bundle.len(), 3);

        let bytes = serialize_bundle(&bundle).unwrap();
        let bundle2 = deserialize_bundle(&bytes).unwrap();
        assert_eq!(bundle2.len(), 3);

        assert_eq!(
            bundle2.get("clojure.core/inc:1").unwrap().name.as_deref(),
            Some("inc")
        );
        assert_eq!(
            bundle2.get("clojure.core/dec:1").unwrap().name.as_deref(),
            Some("dec")
        );
        assert_eq!(
            bundle2
                .get("clojure.core/identity:1")
                .unwrap()
                .name
                .as_deref(),
            Some("identity")
        );
        assert!(bundle2.get("nonexistent").is_none());
    }

    #[test]
    fn test_bundle_with_complex_ir() {
        let mut f = IrFunction::new(Some(Arc::from("complex")), None);
        let p0 = f.fresh_var();
        let p1 = f.fresh_var();
        f.params = vec![(Arc::from("x"), p0), (Arc::from("y"), p1)];

        // Entry block: branch on x
        let entry = f.fresh_block();
        let then_bb = f.fresh_block();
        let else_bb = f.fresh_block();
        let join_bb = f.fresh_block();

        let cond_dst = f.fresh_var();
        f.blocks.push(Block {
            id: entry,
            phis: vec![],
            insts: vec![Inst::CallKnown(cond_dst, KnownFn::IsNil, vec![p0])],
            terminator: Terminator::Branch {
                cond: cond_dst,
                then_block: then_bb,
                else_block: else_bb,
            },
        });

        // Then block: return y
        f.blocks.push(Block {
            id: then_bb,
            phis: vec![],
            insts: vec![],
            terminator: Terminator::Jump(join_bb),
        });

        // Else block: return x
        f.blocks.push(Block {
            id: else_bb,
            phis: vec![],
            insts: vec![],
            terminator: Terminator::Jump(join_bb),
        });

        // Join block: phi + return
        let phi_dst = f.fresh_var();
        f.blocks.push(Block {
            id: join_bb,
            phis: vec![Inst::Phi(phi_dst, vec![(then_bb, p1), (else_bb, p0)])],
            insts: vec![],
            terminator: Terminator::Return(phi_dst),
        });

        let mut bundle = IrBundle::new();
        bundle.insert("test/complex:2".to_string(), f);

        let bytes = serialize_bundle(&bundle).unwrap();
        let bundle2 = deserialize_bundle(&bytes).unwrap();

        let f2 = bundle2.get("test/complex:2").unwrap();
        assert_eq!(f2.params.len(), 2);
        assert_eq!(f2.blocks.len(), 4);

        // Verify branch terminator survived roundtrip
        match &f2.blocks[0].terminator {
            Terminator::Branch {
                cond,
                then_block,
                else_block,
            } => {
                assert_eq!(*cond, cond_dst);
                assert_eq!(*then_block, then_bb);
                assert_eq!(*else_block, else_bb);
            }
            other => panic!("expected Branch, got {other:?}"),
        }

        // Verify phi survived roundtrip
        assert_eq!(f2.blocks[3].phis.len(), 1);
        match &f2.blocks[3].phis[0] {
            Inst::Phi(dst, entries) => {
                assert_eq!(*dst, phi_dst);
                assert_eq!(entries.len(), 2);
            }
            other => panic!("expected Phi, got {other:?}"),
        }
    }

    #[test]
    fn test_bundle_with_subfunctions() {
        let mut outer = make_test_fn("outer", 100);
        let inner = make_test_fn("inner", 200);
        outer.subfunctions.push(inner);

        let mut bundle = IrBundle::new();
        bundle.insert("test/outer:0".to_string(), outer);

        let bytes = serialize_bundle(&bundle).unwrap();
        let bundle2 = deserialize_bundle(&bytes).unwrap();

        let f = bundle2.get("test/outer:0").unwrap();
        assert_eq!(f.subfunctions.len(), 1);
        assert_eq!(f.subfunctions[0].name.as_deref(), Some("inner"));
    }

    #[test]
    fn test_deserialize_invalid_bytes() {
        let result = IrFunction::deserialize(&[0xFF, 0xFE, 0xFD]);
        assert!(result.is_err());

        let result = deserialize_bundle(&[0xFF, 0xFE, 0xFD]);
        assert!(result.is_err());
    }
}
