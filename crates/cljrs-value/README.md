# cljrs-value

Core runtime values and persistent collections for clojurust.

**Phase:** 3 (collections/Value) + 4 (CljxFn, Namespace) + 5 (LazySeq, CljxCons) + 6 (Protocol, ProtocolFn, MultiFn) + 7 (Volatile, Delay, CljxPromise, CljxFuture, Agent) + 6-ext (TypeInstance for defrecord/reify) + B2 (structured-clone boundary) + B3 (shared static arena: intern tables, SharedValue, SharedAtom, ByteBlob) — implemented.

---

## Purpose

Defines `Value`, the single enum that represents every Clojure runtime value,
plus all persistent (immutable, structurally shared) collection types.  The
`cljrs-runtime` crate's `interp` and `tiered` modules operate on `Value`s; its
`builtins` module and `cljrs-stdlib` build the standard library on top of them.

---

## File layout

```
src/
  lib.rs                         — module declarations and re-exports
  compare.rs                     — try_compare: the fallible language comparison policy shared by `compare`, `sort` and sorted-collection keys; crate-private SortKey wrapper + checked() error capture used by SortedMap/SortedSet
  clone.rs                       — SerializedValue (Send+Sync wire form), CloneError, serialize/deserialize for cross-isolate copy boundary (Phase B2); SerializedValue::byte_size for boundary metering; SerializedValue::wire_size for the governor's message-queue charge; serialize_staged/StagedMessage for byte-budgeted, governor-charged staging (issue #518); handles SharedAtom/ByteBlob/Var pass-through (B3 — Var shares its root cell, issue #171)
  error.rs                       — ValueError enum (incl. `MemoryLimitExceeded(cljrs_gc::MemoryLimitExceeded)` and `Cancelled`, uncatchable like `GasExhausted`), ValueResult<T> alias
  hash.rs                        — ClojureHash trait, Murmur3 helpers, JVM-compatible hash_string
  intern.rs                      — (Phase B3) global keyword/symbol intern tables backed by StaticGcPtr; intern_keyword, intern_symbol
  jit_hooks.rs                   — (Phases 10.2/10.5) var-rebind hooks fired by Var::bind; set_var_rebind_hook registers multiple consumers (the compiler JIT stales superseded native code; cljrs-runtime invalidates cross-defn-specialized lowerings)
  keyword.rs                     — Keyword { namespace, name }
  parking.rs                     — optional executor hooks, notification events, borrowed future parking, and Send-only blocking work
  publish.rs                     — (Phase 10.5, GC builds; scope ownership under no-gc) heap-promotion publish barrier: publish_value(Value) -> Value scans for region-allocated boxes, deep-copies them to the GC heap (via clone.rs), or poisons the active regions when the value is opaque to the scan. Called by Var::bind, Atom::new/reset, Volatile::new/reset, CljxPromise::deliver, and cljrs-async channel puts
  shared.rs                      — (Phase B3) SharedValue enum, SharedAtom (Arc<ArcSwap<SharedSlot>>), ByteBlob and SharedSlot (each owns one governor MemoryCharge), promote/demote; PromoteError. Var roots reuse SharedValue via Var::shared_root (issue #171)
  realization.rs                 — fallible boundaries for equality, hashing, and formatting through Rust traits
  regex.rs                       — Pattern (engine-agnostic compiled regex behind Value::Pattern, selected by the regex-full / small-regex features), PatternError, Captures, Matcher (stateful re-find/re-matches driver), MatchPhase, MatchResult
  symbol.rs                      — Symbol { namespace, name }
  type_hint.rs                   — TypeHint enum (^long/^double/^longs/… primitive type tags) + from_tag/is_array/element
  native_object.rs               — NativeObject trait, NativeObjectBox wrapper, gc_native_object helper (Phase 9 interop)
  instance_methods.rs            — InstanceMethods / InstanceMethod: the methods a `reify` instance carries; Value::instance_methods
  types.rs                       — Var, Atom, Namespace, NativeFn, CljxFn, Thunk, LazySeq, CljxCons, ChunkedCons, Protocol, ProtocolFn, ProtocolMethod, MultiFn, Volatile, Delay, CljxPromise, CljxFuture, Agent. The runtime-lock fields of Protocol, MultiFn, Var, Atom, Namespace, LazySeq, Volatile, Delay and Agent watches are `cljrs_gc::mutator::TrackedMutex` (debug builds count held guards so a fiber park can assert none is held — virtual threads Phase 0)
  value.rs                       — Value enum (incl. SharedAtom, ByteBlob variants), MapValue, SetValue, TypeInstance, pr_str, PartialEq, ClojureHash, std::hash::Hash
  collections/
    mod.rs                       — re-exports all collection types
    array_map.rs                 — PersistentArrayMap (≤8 entries, linear scan)
    hash_map.rs                  — PersistentHashMap (32-way HAMT keyed by insertion-sequence index + a red-black tree ordering log, so iteration order matches insertion order deterministically)
    hash_set.rs                  — PersistentHashSet (same index+ordering-log technique as PersistentHashMap)
    list.rs                      — PersistentList (singly-linked cons list)
    queue.rs                     — PersistentQueue (front-list + rear-vector)
    sorted_map.rs                — SortedMap (rpds red-black tree keyed by try_compare order)
    sorted_set.rs                — SortedSet (rpds red-black tree ordered by try_compare)
    share_charge.rs              — (crate-private) ShareCharge: per-version gc_size_extra charge for structurally shared collections (full size, or path-copied nodes when derived from a GC-allocated version); vector/HAMT/red-black path-size estimates
    vector.rs                    — PersistentVector (32-way trie + tail buffer)
    hamt/
      mod.rs                     — re-exports Node and bitmap helpers
      bitmap.rs                  — BITS, WIDTH, fragment, sparse_index, bit_for
      node.rs                    — Node<V> enum (Leaf, Branch, Collision); HAMT trie operations
```

---

## Public API

### `Value`

```rust
pub enum Value {
    // Scalars
    Nil,
    Bool(bool),
    Long(i64),
    Double(f64),
    BigInt(GcPtr<num_bigint::BigInt>),
    BigDecimal(GcPtr<bigdecimal::BigDecimal>),
    Ratio(GcPtr<num_rational::Ratio<num_bigint::BigInt>>),
    Char(char),
    Str(GcPtr<String>),
    Uuid(GcPtr<UuidValue>),
    // Regexes (engine selected by the regex-full / small-regex features)
    Pattern(GcPtr<Pattern>),
    Matcher(GcPtr<Matcher>),
    // Identifiers
    Symbol(GcPtr<Symbol>),
    Keyword(GcPtr<Keyword>),
    // Collections
    List(GcPtr<PersistentList>),
    Vector(GcPtr<PersistentVector>),
    Map(MapValue),
    Set(GcPtr<PersistentHashSet>),
    Queue(GcPtr<PersistentQueue>),
    // Lazy sequences (Phase 5)
    LazySeq(GcPtr<LazySeq>),   // deferred sequence; forced at most once
    Cons(GcPtr<CljxCons>),     // cons cell with lazy-capable tail
    ChunkedCons(GcPtr<ChunkedCons>), // view into an array chunk, then the rest of the seq
    // Runtime objects
    Var(GcPtr<Var>),
    Atom(GcPtr<Atom>),
    SharedAtom(Arc<SharedAtom>),       // cross-isolate mutable ref (Phase B3)
    ByteBlob(Arc<ByteBlob>),           // refcounted immutable byte buffer (Phase B3)
    Namespace(GcPtr<Namespace>),
    NativeFn(GcPtr<NativeFn>),
    CljxFn(GcPtr<CljxFn>),
    // Protocols & Multimethods (Phase 6)
    Protocol(GcPtr<Protocol>),
    ProtocolFn(GcPtr<ProtocolFn>),
    MultiFn(GcPtr<MultiFn>),
    // Concurrency primitives (Phase 7)
    Volatile(GcPtr<Volatile>),
    Delay(GcPtr<Delay>),
    Promise(GcPtr<CljxPromise>),
    Future(GcPtr<CljxFuture>),
    Agent(GcPtr<Agent>),

    // Records / reify (Phase 6-ext)
    TypeInstance(GcPtr<TypeInstance>),
}

pub enum MapValue {
    Array(GcPtr<PersistentArrayMap>),
    Hash(GcPtr<PersistentHashMap>),
}

pub struct UuidValue(pub u128);

impl Value {
    pub fn uuid(value: u128) -> Self;
}
```

`PartialEq` implements cross-type numeric equality (`(= 1 1N)`, `(= 1 1.0)`,
`(= 1.0 1N)`) and sequential collection equality between `List` and `Vector`.
Integral numbers (`Long`, `BigInt`, whole `Double`) are compared by *exact*
mathematical value — no float rounding, so `(= 9007199254740993N 9007199254740992.0)`
is false — which keeps `=` transitive; `ClojureHash` hashes all three the same
way (Long hash when it fits in `i64`, otherwise the decimal-string hash), so
equal values always hash equally.

`Display` / `pr_str` produce Clojure-readable output.

### `Symbol` / `Keyword`

```rust
pub struct Symbol   { namespace: Option<Arc<str>>, name: Arc<str>, version: Option<Arc<str>> }
pub struct Keyword  { namespace: Option<Arc<str>>, name: Arc<str> }
```

Both support `simple(name)`, `qualified(ns, name)`, `parse(str)`, and
`full_name() -> String`. `Symbol` additionally carries an optional git-commit
`version` (the `@<hash>` suffix) with `versioned_name() -> String`. Free
helpers used by all execution tiers to detect versioned names:
`symbol::is_commit_hash(s) -> bool` and
`symbol::split_version(name) -> (&str, Option<&str>)`.

### `regex` — `Pattern` / `Captures` / `Matcher`

`Value::Pattern` holds a `GcPtr<Pattern>`, never an engine type directly.
`Pattern` is the only place in the workspace that names a regex engine, so the
engine is a build-time choice (see [Features](#features)):

```rust
pub struct Pattern(/* regex::Regex or regex_lite::Regex */);

impl Pattern {
    pub fn new(pattern: &str) -> Result<Pattern, PatternError>;
    pub fn as_str(&self) -> &str;
    pub fn captures<'h>(&self, haystack: &'h str) -> Option<Captures<'h>>;
    /// Whole-haystack match (Java `Matcher.matches()`), via a `\A(?:…)\z` twin
    /// compiled once per Pattern — neither engine has an anchored search, and
    /// span-filtering an unanchored one loses to leftmost-first (`a|ab`).
    pub fn captures_full<'h>(&self, haystack: &'h str) -> Option<Captures<'h>>;
    pub fn captures_at<'h>(&self, haystack: &'h str, start: usize) -> Option<Captures<'h>>;
    pub fn replace<'h>(&self, haystack: &'h str, replacement: &str) -> Cow<'h, str>;
    pub fn replace_all<'h>(&self, haystack: &'h str, replacement: &str) -> Cow<'h, str>;
    pub fn split<'h>(&self, haystack: &'h str) -> impl Iterator<Item = &'h str>;
    pub fn splitn<'h>(&self, haystack: &'h str, limit: usize) -> impl Iterator<Item = &'h str>;
}

impl Clone for Pattern {}
impl fmt::Display for Pattern {}   // the pattern source
impl Trace for Pattern {}          // leaf: no GcPtr fields

/// Engine-independent compile failure; carries the engine's message.
pub struct PatternError(/* private */);
impl fmt::Display for PatternError {}
impl std::error::Error for PatternError {}

/// A successful match, borrowing the haystack.
pub struct Captures<'h>(/* private */);

impl<'h> Captures<'h> {
    pub fn full(&self) -> &'h str;        // group 0
    pub fn start(&self) -> usize;         // byte offset where group 0 begins
    pub fn end(&self) -> usize;           // byte offset past group 0
    pub fn group_count(&self) -> usize;   // groups incl. group 0; ≥ 1
    pub fn groups(&self) -> impl Iterator<Item = Option<&'h str>> + '_;
}
```

`Matcher` is the stateful driver behind `re-find`/`re-matches`/`re-seq`: it
holds `pattern: GcPtr<Pattern>` plus a haystack and walks matches left to
right, one per `next()` call. With `match_all` set (`re-matches`) the search is
anchored to the whole haystack — Java's `Matcher.matches()` semantics — and
yields at most one match: the next `next()` is `Complete` either way.

```rust
/// Matching's payload is the byte offset the next search resumes from: the end
/// of the match, bumped one character past a zero-width one (Java `find`), so
/// `#"a*"` terminates instead of re-finding the empty match forever.
pub enum MatchPhase { New, Matching(usize), Complete }

pub struct Matcher { pub pattern: GcPtr<Pattern>, /* haystack, state, match_all */ }

impl Matcher {
    pub fn new(pattern: Pattern, source: String, match_all: bool) -> Matcher;
    /// As `new`, sharing an allocated pattern so its anchored form is compiled once.
    pub fn from_ptr(pattern: GcPtr<Pattern>, source: String, match_all: bool) -> Matcher;
    pub fn next(&self) -> MatchPhase;            // advance; Complete once exhausted
    pub fn capture(&self) -> Option<MatchResult>; // last match, owned
    pub fn phase(&self) -> MatchPhase;
}

impl Clone for Matcher {}
impl Trace for Matcher {}

/// Owned form of a match — outlives the haystack borrow.
pub struct MatchResult { pub full: String, pub groups: Vec<Option<String>> }

impl MatchResult {
    pub fn new(cap: &Captures<'_>) -> MatchResult;
    /// Str for a group-less match, Vector of groups otherwise (Clojure's
    /// re-find return shape).
    pub fn to_value(&self) -> Value;
}
```

### Phase B3 — Shared static arena

#### Intern tables (`intern` module)

```rust
pub fn intern_keyword(namespace: Option<&str>, name: &str)
    -> StaticGcPtr<Keyword>;
pub fn intern_symbol(namespace: Option<&str>, name: &str, version: Option<&str>)
    -> StaticGcPtr<Symbol>;
```

Global `OnceLock<Mutex<HashMap<…>>>` tables.  First call allocates the
`Keyword`/`Symbol` into program-lifetime memory via `static_alloc`; subsequent
calls return a clone of the same `StaticGcPtr` (pointer-stable identity across
all isolates).

#### `SharedValue` and `SharedAtom` (`shared` module)

```rust
pub enum SharedValue {
    Nil, Bool(bool), Long(i64), Double(f64), Char(char), Uuid(u128),
    Str(Arc<str>),
    Keyword(StaticGcPtr<Keyword>),
    Symbol(StaticGcPtr<Symbol>),
    ByteBlob(Arc<ByteBlob>),          // BEAM off-heap-binary trick
}

/// Immutable shared byte buffer.  Owns one governor charge
/// (`MemoryClass::SharedValue`) for its bytes, however many `Arc`s exist.
pub struct ByteBlob { /* Box<[u8]>, Option<MemoryCharge> */ }
impl ByteBlob {
    pub fn new(bytes: impl Into<Box<[u8]>>) -> Self   // strict refusal raises a runtime fault
    pub fn try_new(bytes: impl Into<Box<[u8]>>) -> Result<Self, MemoryLimitExceeded>
    pub fn try_with(len: usize, fill: impl FnOnce() -> Box<[u8]>)
        -> Result<Self, MemoryLimitExceeded>          // reserves before building the buffer
    pub fn as_bytes(&self) -> &[u8]
    pub fn charged_bytes(&self) -> usize
}
impl Deref<Target = [u8]> + AsRef<[u8]> + From<Vec<u8>> + From<&[u8]> for ByteBlob

/// One value stored in a `SharedAtom`; owns the governor charge for its
/// `Arc` allocation and string payload.
pub struct SharedSlot { /* SharedValue, Option<MemoryCharge> */ }
impl SharedSlot {
    pub fn new(value: SharedValue) -> Self              // strict refusal raises a runtime fault
    pub fn try_new(value: SharedValue) -> Result<Self, MemoryLimitExceeded>
    pub fn value(&self) -> &SharedValue
    pub fn charged_bytes(&self) -> usize
}
impl Deref<Target = SharedValue> + AsRef<SharedValue> for SharedSlot

pub struct SharedAtom {
    pub cell: Arc<ArcSwap<SharedSlot>>,
    pub meta: Mutex<Option<SharedValue>>,
}

impl SharedAtom {
    pub fn new(val: SharedValue) -> Self
    pub fn try_new(val: SharedValue) -> Result<Self, MemoryLimitExceeded>
    pub fn deref_val(&self) -> Arc<SharedSlot>      // atomic load
    pub fn reset(&self, val: SharedValue) -> Arc<SharedSlot>
    pub fn try_reset(&self, val: SharedValue) -> Result<Arc<SharedSlot>, MemoryLimitExceeded>
    pub fn swap<F>(&self, f: F) -> Arc<SharedSlot>  // CAS-retry (closure form)
    pub fn compare_and_set(&self, current: &Arc<SharedSlot>, new: SharedValue) -> bool
    pub fn try_compare_and_set(&self, current: &Arc<SharedSlot>, new: SharedValue)
        -> Result<bool, MemoryLimitExceeded>
}

/// `memory` is set when the governor refused the shared allocation.
pub struct PromoteError { pub type_name: &'static str, pub memory: Option<MemoryLimitExceeded> }
impl PromoteError {
    pub fn not_promotable(type_name: &'static str) -> Self
    pub fn memory_limit(type_name: &'static str, error: MemoryLimitExceeded) -> Self
    pub fn into_value_error(self) -> ValueError   // MemoryLimitExceeded or Other(message)
}

pub fn promote(value: &Value)   -> Result<SharedValue, PromoteError>;
pub fn demote (sv:    &SharedValue) -> Value;
```

`promote` converts an isolate-local `Value` to `SharedValue` (fails for
closures, resources, atoms, …).  `demote` converts back into a fresh
isolate-local `Value`.  `compare_and_set` is the single lock-free CAS that
backs the Clojure-level `compare-and-set!` and the `swap!` retry loop (callers
that must run interpreter code between load and store use it instead of the
closure-based `swap`).  The `try_*` forms reserve the new slot before they
publish it, so a strict-mode refusal leaves the atom's value unchanged; the
runtime's `shared-atom`, `reset!`, `swap!`, and `compare-and-set!` use them.
Promoting a byte array reserves its blob before copying the bytes.

#### Var roots — two-tier, promote-on-`def` (issue #171)

A var's *root* binding uses the **same** cross-isolate mechanism as
`shared-atom`.  `Var` carries two slots:

```rust
pub struct Var {
    pub value: TrackedMutex<Option<Value>>,                   // isolate-local fast path
    pub shared_root: Arc<ArcSwap<Option<SharedValue>>>,       // cross-isolate mirror (B3)
    binding_generation: AtomicU64,                            // local root revision
    // …namespace, name, is_macro, meta, watches
}

impl Var {
    pub fn deref(&self) -> Option<Value>          // reads the local fast path
    pub fn binding_generation(&self) -> u64       // revision for dependent caches
    pub fn deref_shared(&self) -> Option<Value>   // demotes the shared cell
    pub fn bind(&self, v: Value)                  // promote-on-def: updates both slots
    pub fn from_shared_root(ns, name, is_macro, shared_root) -> Self  // receiver side
}
```

- **Reads stay local.** Every var deref, the IR tier, and the JIT/AOT `rt_*`
  ABI read `value` — promotion never touches it, so inline caches and
  pointer-identity assumptions in compiled code remain valid (no JIT
  regression).
- **`bind` promotes-on-write.** `def` / `alter-var-root` / `set!` all funnel
  through `Var::bind`, which mirrors the new root into `shared_root` when it is
  promotable, clears it to `None` otherwise, and then advances
  `binding_generation`. Dependent caches can therefore track one Var without
  process-global invalidation. `def` is rare, so this write-path cost is
  acceptable.
- **Crossing isolates.** `clone::serialize` passes the `shared_root` `Arc`
  through (both isolates share the same cell); the receiver rebuilds the var
  with `from_shared_root`, seeding its local slot from the demoted snapshot.
  A var bound to a **non-promotable** root (closure / native resource) is
  *explicitly isolate-local* (ADR option (b)): `serialize` returns
  `CloneError::NotShareable { type_name: "var" }` — a non-silent boundary
  error.  Var-root watches stay isolate-local (the shared cell carries no
  watch callbacks), matching `shared-atom`.

### `ClojureHash`

```rust
pub trait ClojureHash { fn clojure_hash(&self) -> u32; }
```

Implemented for `Value` using Murmur3 + JVM `String.hashCode` semantics.
Whole-number doubles hash like their `Long` equivalent.

`hash.rs` also exports the building blocks:

- `hash_i64(i64) -> u32` — Clojure's `Murmur3.hashLong`: Murmur3 over the low
  then high 32-bit word (`0` hashes to `0`), so `(hash 1)` is `1392991556` as
  on the JVM. The words are mixed separately, never XOR-folded first.
- `hash_u128(u128) -> u32` — the same Murmur3 construction over four words (UUIDs).
- `hash_string(&str) -> u32`, `murmur3_mix(u32) -> u32` (the `fmix32` finalizer),
  `hash_combine_ordered`, `hash_combine_unordered`.

### Collections

| Type | Description | Key operations |
|---|---|---|
| `PersistentList` | Singly-linked cons list | `cons`, `first`, `rest`, `count` (O(1)) |
| `PersistentVector` | 32-way trie + tail buffer | `conj`, `nth`, `assoc_nth`, `pop`, `iter`, `map_entry`, `is_map_entry` |
| `PersistentArrayMap` | Flat key/value vec, ≤8 entries | `assoc` (returns `AssocResult`), `get`, `dissoc`, `iter` |
| `PersistentHashMap` | 32-way HAMT index (key→seq) + red-black ordering log (seq→(key,val)); iterates in insertion order | `assoc`, `get`, `dissoc`, `merge`, `iter`, `keys`, `vals` |
| `PersistentHashSet` | Same index+ordering-log technique; iterates in insertion order | `conj`, `disj`, `contains`, `iter` |
| `PersistentQueue` | Front-list + rear-vector | `enqueue`, `dequeue`, `peek` |
| `SortedMap` | Red-black tree, keys ordered by `try_compare` | `try_assoc`, `assoc`, `get`, `dissoc`, `try_from_pairs`, `from_pairs`, `iter`, `keys`, `vals` |
| `SortedSet` | Red-black tree, elements ordered by `try_compare` | `try_conj`, `conj`, `try_conj_mut`, `conj_mut`, `disj`, `contains`, `try_from_iter`, `iter` |

`PersistentArrayMap::assoc` returns `AssocResult::Array(Self)` while under the
threshold, or `AssocResult::Promote(Vec<(Value, Value)>)` when the map is full.
`MapValue::assoc` handles the transparent promotion to `PersistentHashMap`.

#### Sorted-key comparison (`compare`)

```rust
pub fn try_compare(a: &Value, b: &Value) -> ValueResult<Ordering>;
```

`try_compare` (re-exported at the crate root) is the one comparison policy for
`clojure.core/compare`, default `sort`, and the key order of `SortedMap` /
`SortedSet`. It orders `nil` first, then within a family: booleans, numbers
(any mix of numeric types, by value — `1` and `1.0` are equivalent), strings,
characters, keywords and symbols (namespace then name), UUIDs, and vectors
(element-wise). Metadata is ignored. Every other pair — maps, sets, lists,
functions, reference types, or values of unrelated families — is an error, so
a sorted collection never merges two distinct keys (issue #514).

`SortedMap::try_assoc`, `SortedSet::try_conj` / `try_conj_mut`,
`try_from_pairs` / `try_from_iter`, and `MapValue::try_assoc` /
`SetValue::try_conj` / `try_conj_mut` report such a key as an error and leave
the original collection unchanged; user-facing paths (`sorted-map`,
`sorted-set`, `conj`, `assoc`, `assoc-in`, `into`, compiled `rt_assoc` /
`rt_conj`) use them. The infallible `assoc` / `conj` / `from_pairs` /
`FromIterator` forms are for keys known to be comparable and ignore an
incomparable one. Lookups (`get`, `contains_key`, `contains`) and removals
(`dissoc`, `disj`) of an incomparable key find nothing.

`Value`'s Rust `Ord` impl is a separate infallible ordering for internal use;
it is not used for sorted keys.

### Keyword-argument rest normalization

```rust
pub fn Value::from_kwargs_rest(entries: Vec<Value>) -> Result<Value, ValueError>;
```

Clojure's `seq-to-map-for-destructuring`: the value a *map-shaped* variadic
rest pattern (`[& {:keys [a b]}]`) destructures against, given the trailing
arguments as a flat vector. Zero or one argument returns that argument
verbatim — so `(f {:a 1})` binds the caller's own map (sortedness and metadata
intact) and `(f)` / `(f nil)` bind `nil`; two or more are alternating
key/value pairs, optionally closed by a trailing map whose entries merge over
and beat them. A dangling key is a `ValueError`, not a dropped argument.

This lives here rather than in a tier because every tier has to agree on it:
the tree-walker calls it from `bind_fn_params`, and the IR interpreter and
compiled code reach it through `KnownFn::KwargsMap` / `rt_kwargs_map`. Issue
#368 was those paths disagreeing.

All collections implement `PartialEq`, `Debug`, `Clone`, and `cljrs_gc::Trace`.
`PersistentList`, `PersistentVector`, and `PersistentHashSet` implement
`std::iter::FromIterator<Value>`.

A `PersistentVector` may be tagged as a **map entry** — the `[key val]` pairs
produced by seq'ing a map, `find`, or the `map-entry` builtin.
`PersistentVector::map_entry(key, val)` builds one; `is_map_entry()` reads the
tag (there is also a `Value::map_entry(k, v)` / `Value::is_map_entry()`
convenience pair). The tag is invisible to equality, hashing, and printing —
`(= (first {:a 1}) [:a 1])` still holds — and it exists only so `map-entry?`
can distinguish real entries from plain 2-element vectors. As in Clojure, any
derived vector (`conj`, `assoc_nth`, `pop`, `from_iter`, ...) is a plain
vector again.

### Transient collections

`TransientVector`, `TransientMap`, and `TransientSet` provide the mutable
construction phase used by `transient`, the bang operations, and
`persistent!`. Their read methods support the same indexed/associative lookup
interface as their persistent counterparts while the transient is active.

```rust
impl TransientVector {
    pub fn new() -> Self;
    pub fn new_from_vector(vector: &rpds::VectorSync<Value>) -> Self;
    pub fn append(&self, value: Value) -> ValueResult<()>;
    pub fn pop(&self) -> ValueResult<()>;
    pub fn set(&self, index: usize, value: Value) -> ValueResult<()>;
    pub fn count(&self) -> usize;
    pub fn get(&self, index: usize) -> Option<Value>;
    pub fn persistent(&self) -> ValueResult<PersistentVector>;
}

impl TransientMap {
    pub fn new() -> Self;
    pub fn new_from_map(map: &PersistentHashMap) -> Self;
    pub fn assoc(&self, key: Value, value: Value) -> ValueResult<()>;
    pub fn dissoc(&self, key: &Value) -> ValueResult<()>;
    pub fn find(&self, key: &Value) -> Option<(Value, Value)>;
    pub fn get(&self, key: &Value) -> Option<Value>;
    pub fn contains_key(&self, key: &Value) -> bool;
    pub fn count(&self) -> usize;
    pub fn persistent(&self) -> ValueResult<PersistentHashMap>;
}

impl TransientSet {
    pub fn new() -> Self;
    pub fn new_from_set(set: &PersistentHashSet) -> Self;
    pub fn conj(&self, value: Value) -> ValueResult<()>;
    pub fn disj(&self, value: &Value) -> ValueResult<()>;
    pub fn contains(&self, value: &Value) -> bool;
    pub fn count(&self) -> usize;
    pub fn persistent(&self) -> ValueResult<PersistentHashSet>;
}
```

All three implement `Default`, `Clone`, `ClojureHash`, and `Trace`.

All collection Trace impls also override `gc_size_extra` to report the heap
bytes owned by each collection beyond the GcBox struct.  The table gives the
**full** charge.  `PersistentVector`, `PersistentHashMap`, `PersistentHashSet`,
`SortedMap`, and `SortedSet` instead charge only their path-copied nodes —
O(log n), see `vector_path_bytes`, `hamt_path_bytes`, and `rb_path_bytes` in
`share_charge.rs` — when the version was derived by one update (`conj`,
`assoc`, `assoc_nth`, `dissoc`, `disj`, `pop`, or a no-op of these) from a
version already allocated behind a `GcPtr`, because that parent's box already
accounts for the shared nodes.  They charge the full amount when:

- built wholesale (`empty`, `from_iter`, `from_pairs`, `from_vector`,
  `map_entry`, an in-place `conj_mut`) or cloned;
- derived from a version that was never GC-allocated (a Rust-side builder
  loop), since the result then owns every node;
- the count reaches twice that of the nearest fully charged ancestor, so a
  chain of `n` updates charges O(n) element bytes in total plus O(log n) per
  step, and a collection cannot grow past twice the size last admitted in
  full.

When a fully charged ancestor is collected, a surviving derived version is
under-counted by less than twice that ancestor's full charge.  Each box still
returns exactly its own stored header size when swept.  Approximations used:

| Type | Formula |
|------|---------|
| `PersistentArrayMap` | `16 + capacity × size_of::<Value>()` |
| `PersistentHashMap` | `n × (88 + 2×size_of::<Value>())` |
| `PersistentHashSet` | `n × (88 + size_of::<Value>())` |
| `PersistentVector` | `n × (24 + size_of::<Value>())` |
| `SortedMap` | `n × (40 + 2×size_of::<Value>())` |
| `SortedSet` | `n × (40 + size_of::<Value>())` |
| `TransientMap/Set` | full HashMap/Set charge of the inner map (locked at alloc) |
| `TransientVector` | same as Vector (locked at alloc) |
| `ObjectArray` | `capacity × size_of::<Value>()` |
| Primitive arrays | `capacity × size_of::<T>()` |
| `BoundFn` | `capacity × (1 + size_of::<usize>() + size_of::<Value>())` |
| `ExceptionInfo` | `message.capacity()` |

The 40-byte per-entry overhead for HAMT/RBTree is: 16 bytes `Arc` ref-counts +
16 bytes `EntryWithHash`/left-right pointers + 8 bytes tree-node sharing.  The
24-byte overhead for trie vector elements is: 16 bytes `Arc` overhead + 8 bytes
thin pointer in the leaf-node Vec.

### `CljxFn` / `CljxFnArity` (Phase 4)

```rust
// Requires cljrs-reader (for the Form body).
pub struct CljxFnArity {
    pub params: Vec<Arc<str>>,        // positional param names
    pub rest_param: Option<Arc<str>>, // name after & (if any)
    pub body: Arc<[Form]>,            // forms in this arity's body (shared by clones)
    pub charge_body: bool,            // false when another closure from the same site pays for `body`
    pub param_hints: Vec<Option<TypeHint>>, // primitive type hint per param (^long, …)
    pub rest_hint: Option<TypeHint>,         // hint on the rest param (rarely used)
    // (also: destructure_params, destructure_rest, ir_arity_id)
}

pub struct CljxFn {
    pub name: Option<Arc<str>>,  // bound to the fn inside its own body
    pub label: Option<Arc<str>>, // for error messages only; set on inline protocol method impls
    pub arities: Vec<CljxFnArity>,
    pub closed_over_names: Vec<Arc<str>>,
    pub closed_over_vals: Vec<Value>,
    pub is_macro: bool,
    pub is_async: bool,       // ^:async — dispatched via the async runtime when one is registered
    pub defining_ns: Arc<str>,
    pub self_ptr: Option<GcPtr<CljxFn>>, // back-pointer for named-fn pointer identity (issue #194)
}
impl CljxFn {
    pub fn display_name(&self) -> &str; // name, else label, else "fn"
}
```

`CljxFnArity::heap_size()` is what `CljxFn::gc_size_extra` charges per arity;
`body_heap_size()` is its body share, which is 0 when `charge_body` is false.
Closures re-instantiated from one `fn` source site share their body `Arc`, and
only the first is charged for it (see `ExpansionCache::claim_function_body_charge`
in `cljrs-reader`), so N closures account one body, not N.

`is_async` is set by the interpreter when a `fn`/`defn` carries `^:async` (or an
`{:async true}` attr-map). `CljxFn::new` defaults it to `false`;
`cljrs_runtime::env`'s `dispatch_if_async` checks it at call time.

`self_ptr` is set immediately after `GcPtr::new(cljrs_fn)` in `eval_fn` (for
named anonymous functions) so that the self-reference returned from the function
body is the *same* `GcPtr` as the outer binding, preserving pointer-equality
semantics (`(= f (f))` → `true`).  `CljxFn::new` defaults it to `None`.

### Var-rebind hooks (`jit_hooks`, Phases 10.2/10.5)

```rust
/// Register a rebind hook. Multiple hooks may be registered; each is called
/// with (old_value, new_value) in registration order.
pub fn set_var_rebind_hook(f: impl Fn(&Value, &Value) + Send + Sync + 'static);
```

`Var::bind` invokes every registered hook (via `notify_var_rebind`) whenever
it overwrites an existing binding.  Two consumers exist: the JIT stales and
reclaims native code compiled for the superseded definition (10.2), and
`cljrs_runtime::tiered`'s defn registry invalidates lowerings of *other* functions that
specialized against it (10.5).  When no hook is registered the cost is a
single atomic flag load.

### Heap-promotion publish barrier (`publish`, Phase 10.5 — GC builds)

```rust
/// Prepare a value for publication into a program-lifetime cell (or another
/// thread): returns the value to store — the original when no region-
/// allocated box is reachable, or a heap deep-copy when one is.  Values
/// opaque to the scan (closures, unrealized lazy seqs, native objects)
/// poison the thread's active regions instead
/// (cljrs_gc::region::poison_active_regions), retiring them at scope close.
/// One thread-local depth check when no region is open.
pub fn publish_value(v: Value) -> Value;
```

The runtime safety net for bump regions coexisting with the tracing GC:
correctness never depends on escape analysis being perfect.  Invoked by
`Var::bind`, `Atom::new`/`Atom::reset`, `Volatile::new`/`Volatile::reset`,
`CljxPromise::deliver`, and `cljrs-async`'s channel puts.
Under `no-gc`, regional destinations transfer backing scopes.
Replaceable cells, Var roots, and channel entries use cached leases. Publication preserves object identity.

### `Namespace` (Phase 4)

```rust
pub struct Namespace {
    pub name: Arc<str>,
    pub interns: TrackedMutex<HashMap<Arc<str>, GcPtr<Var>>>, // own vars
    pub refers: TrackedMutex<HashMap<Arc<str>, GcPtr<Var>>>,  // imported names
    pub aliases: TrackedMutex<HashMap<Arc<str>, Arc<str>>>,   // ns alias → ns name
    pub source_file: TrackedMutex<Option<Arc<str>>>,          // path the ns was loaded from
    pub git_repo_root: TrackedMutex<Option<Arc<str>>>,        // repo root of source_file, if any
    pub is_versioned: bool,                                   // true for `name@commit` namespaces
    pub meta: TrackedMutex<Option<Value>>,                    // from `(ns ^{...} name ...)` / attr-map
    pub refer_clojure_filter: TrackedMutex<Option<ReferClojureFilter>>, // from `(:refer-clojure ...)`
}

impl Namespace {
    pub fn new(name: impl Into<Arc<str>>) -> Self;
    pub fn new_versioned(name: impl Into<Arc<str>>) -> Self;
    pub fn set_source_location(&self, file: &str, repo_root: Option<&str>);
    pub fn get_meta(&self) -> Option<Value>;
    pub fn set_meta(&self, m: Value);
}
```

### `ReferClojureFilter` (Phase 4)

How much of `clojure.core` a namespace auto-refers, as narrowed by an
`(:refer-clojure ...)` clause in `ns`.  `None` on the namespace means the
default: every public core name is referred.  Applied by
`GlobalEnv::refer_core`, and only there — an explicit refer (`refer_all` /
`refer_named`) bypasses it.

```rust
#[derive(Debug, Clone, Default)]
pub struct ReferClojureFilter {
    pub only: Option<HashSet<Arc<str>>>,     // `:only` — nothing outside this set is referred
    pub exclude: HashSet<Arc<str>>,          // `:exclude` — never referred
    pub rename: HashMap<Arc<str>, Arc<str>>, // `:rename` — core name → local name
}

impl ReferClojureFilter {
    /// The local name `name` is referred under, or `None` when dropped.
    pub fn local_name(&self, name: &Arc<str>) -> Option<Arc<str>>;
}
```

A renamed name is *not* also referred under its original name, matching
`clojure.core/refer`.  `local_name` is a pure lookup: validating the filter
against what core actually defines, and rejecting two names that collide on
one local name, happens once in `GlobalEnv::set_refer_clojure_filter`.

### `Thunk` / `LazySeq` / `CljxCons` / `ChunkedCons` (Phase 5)

```rust
pub trait Thunk: std::fmt::Debug + cljrs_gc::Trace {
    fn force(&self) -> ValueResult<Value>;
}

pub struct Realizer { /* isolate thread and optional fiber id */ }
impl Realizer {
    pub fn current() -> Self;
    pub fn ensure_can_wait(self) -> Result<(), String>;
}

pub enum LazySeqState {
    Pending(Rc<dyn Thunk>),
    Realizing { owner: Realizer, thunk: Rc<dyn Thunk> },
    Forced(Value),
    Error(String),
    Thrown(Value), // thunk threw a Clojure value; cached and traced
}
pub struct LazySeq { pub state: TrackedMutex<LazySeqState> }
impl LazySeq {
    pub fn new(thunk: Box<dyn Thunk>) -> Self;
    pub fn try_realize(&self) -> ValueResult<Value>;
    pub fn realize(&self) -> Value;
    pub fn error(&self) -> Option<String>;
}
pub struct CljxCons { pub head: Value, pub tail: Value }

pub struct ChunkedCons { /* shared array, offset, rest */ }
impl ChunkedCons {
    pub fn seq(items: Vec<Value>, rest: Value) -> Value; // `rest` when items is empty
    pub fn head(&self) -> &Value;
    pub fn chunk(&self) -> &[Value];                     // elements left, head included
    pub fn rest(&self) -> &Value;                        // what follows the chunk
    pub fn tail(&self) -> Value;                         // seq after head
    pub fn with_rest(&self, rest: Value) -> Value;       // same array, new rest
}
```

A chunked seq is a `ChunkedCons`: views into one chunk share its array, so stepping copies
no elements and native code reads a chunk as a slice. A view is never empty.

`Thunk` implementations live in `cljrs-runtime`, so this crate needs no evaluator dependency.
The realization state retains the traced thunk while user code runs without the cell lock.
Other fibers wait for the result. Cancellation or a panic restores `Pending` and wakes waiters so another reader can retry.
A thunk reports cancellation as `ValueError::Cancelled`, which is returned typed and never
cached; returning an error (rather than unwinding) keeps a caller's locks unpoisoned.
A thunk error of `ValueError::Thrown(v)` (a Clojure `throw` / `ex-info`) is published like a
forced result, cached as `Thrown(v)`, and returned as `ValueError::Thrown(v)` to this and
every later reader, so `catch` sees the original exception with its `ex-data`.
Any other thunk error is cached as its message and returned as `ValueError::Other`, so a
real exception raised during cancellation cleanup is still an ordinary, catchable error.
`LazySeq::error()` reports a cached thrown value by its display form. `Delay` caches
failures the same way.

`Realizer` identifies both monitor owners and realization owners.
`ensure_can_wait` rejects a carrier wait on a fiber that needs the same thread to resume.
`try_realize` returns this error without changing the cell. Runtime sequence operations use this fallible entry point.
The legacy `realize` helper returns nil for cached thunk errors, panics on an unsafe carrier
wait, and continues a cancellation as the private parking unwind.
Its infallible trait callers cannot return a transient wait error.

### `parking` (virtual threads Phase 2)

```rust
pub type BlockingResult = Box<dyn Any + Send>;
pub type BlockingJob = Box<dyn FnOnce() -> BlockingResult + Send>;
pub struct Hooks {
    pub current: fn() -> Option<u64>,
    pub cancelled: fn() -> bool,
    pub park: fn(Pin<&mut dyn Future<Output = ()>>, Option<Duration>) -> bool,
    pub sleep: fn(Duration),
    pub blocking: fn(BlockingJob) -> BlockingResult,
}
pub fn install(hooks: Hooks);
pub fn current() -> Option<u64>;
pub fn cancelled() -> bool; // the running fiber is being cancelled
pub fn park<F: Future>(future: F) -> F::Output;
pub fn block_on<F: Future>(future: F) -> F::Output;
pub fn sleep(duration: Duration);
pub fn blocking<F, T>(job: F) -> T
where F: FnOnce() -> T + Send + 'static, T: Send + 'static;
pub fn resume_cancelled() -> !; // unwind a cancelled fiber with a private payload
pub fn catch_cancelled<T>(operation: impl FnOnce() -> T) -> ValueResult<T>;

pub struct Event { /* Default + Debug */ }
impl Event {
    pub fn listen(&self) -> Listener<'_>;
    pub fn notify_all(&self);
}
pub struct Listener<'a> { /* Future<Output = ()> + Drop */ }
impl Listener<'_> {
    pub fn wait(self, timeout: Option<Duration>) -> bool;
}
```

`Event` keeps registered wakers in a map keyed by listener id, so registering, updating and dropping a listener are O(1) however many fibers wait on it; `notify_all` wakes every current listener.
Native fibers install the executor hooks once. This crate does not depend on Tokio.
`park` accepts borrowed futures inside a fiber. `block_on` also supports notification futures outside a fiber with an OS-thread wait.
`sleep` and `blocking` keep their direct behavior outside fibers.
Managed values require precise roots across a park and cannot cross worker threads.
A park in a cancelled fiber unwinds with `resume_cancelled`. `catch_cancelled` turns
only that payload into `ValueError::Cancelled` and rethrows every other panic.
`NativeFn` wrappers and C-ABI bridges use it so cancellation never unwinds through
foreign frames.

A listener registers before its caller checks the protected condition.
`notify_all` wakes every listener, and listener destruction removes its waker.
`wait` returns false on timeout. It parks a fiber or waits on a Condvar outside fibers.
Owner-aware callers use `Realizer::ensure_can_wait` before a potentially unsafe carrier wait.

### `TypeInstance` (Phase 6-ext — defrecord/deftype/reify)

```rust
pub enum DatatypeKind { Record, Type, Reify }
pub struct TypeInstance {
    pub type_tag: Arc<str>,                        // type name, or a gensym for reify
    pub kind: DatatypeKind,                        // the form that made it
    pub fields: MapValue,                          // keyword → value (immutable fields)
    pub mutable: Option<GcPtr<crate::types::Atom>>, // keyword → value, deftype only
    pub methods: Option<InstanceMethods>,          // reify only
}
impl TypeInstance {
    pub fn is_record(&self) -> bool;
    /// Same type, other fields. An error for a `reify` instance, as in Clojure.
    pub fn with_fields(&self, fields: MapValue) -> ValueResult<Self>;
}
impl Value {
    pub fn as_map(&self) -> Option<&MapValue>;     // a map or a record, through metadata
}
```

Used by `defrecord` (named type_tag, generates `->Name`/`map->Name` constructors),
`deftype` (named type_tag, `->Name` only), and `reify` (gensym'd type_tag, no
constructors).  Supports keyword field access `(:field rec)`, `get`, `assoc`
(returns new TypeInstance), and `count`.  `assoc` goes through
`TypeInstance::with_fields`, so it refuses a `reify` instance.

Only a `Record` is a map to Clojure code: `Value::as_map` gives its fields, and
`is_coll` is true for it.  The other two kinds keep their fields in the same
place, but have no such view, so `map?`, `keys` and `conj` do not take them.

`methods` holds the impls of a `reify` instance, which close over the locals of
the evaluation that made it.  Protocol dispatch, `satisfies?` and the compiled
dispatch cache read them through `Value::instance_methods()` before the
per-type table of the `Protocol`.  An instance with `methods` equals only
itself, hashes by identity, and does not cross an isolate boundary (as for a
fn).  `with-meta` copies share the table and so stay equal.

`mutable` holds a `deftype`'s `^:unsynchronized-mutable` / `^:volatile-mutable`
fields in one interior-mutable cell — an `Atom` over a keyword→value map — so
`set!` updates them in place and every clone of the instance sees the write.
It is `None` for `defrecord`, `reify`, and an all-immutable `deftype`.
Instances are `!Send`, so one shared cell needs no stronger volatility than an
`Atom`, and the two mutability markers behave identically.  `assoc`/`assoc-in`
and `with-meta` carry the cell through; `serialize` folds the slot *values*
into the field map and `deserialize` restores `mutable: None`, since mutability
itself is runtime state that does not cross a clone boundary.

```rust
pub struct InstanceMethod {
    pub protocol: GcPtr<Protocol>,
    pub name: Arc<str>,
    pub function: Value,
}
pub struct InstanceMethods(/* Arc<[InstanceMethod]> */);
impl InstanceMethods {
    pub fn new(methods: Vec<InstanceMethod>) -> Self;
    pub fn implements(&self, protocol: &GcPtr<Protocol>) -> bool;
    pub fn get(&self, protocol: &GcPtr<Protocol>, name: &str) -> Option<&Value>;
    pub fn identity(&self) -> *const ();
}
impl Value { pub fn instance_methods(&self) -> Option<&InstanceMethods>; }
```

### `Volatile` / `Delay` / `CljxPromise` / `CljxFuture` / `Agent` (Phase 7)

```rust
pub struct Volatile { pub value: TrackedMutex<Value>, /* private ownership state */ }
impl Volatile {
    pub fn new(value: Value) -> Self;
    pub fn deref(&self) -> Value;
    pub fn reset(&self, value: Value) -> Value;
}

pub enum DelayState {
    Pending(Rc<dyn Thunk>),
    Realizing { owner: Realizer, thunk: Rc<dyn Thunk> },
    Forced(Value),
    Error(String),
    Thrown(Value), // as LazySeqState::Thrown
}
pub struct Delay { pub state: TrackedMutex<DelayState> }
impl Delay {
    pub fn new(thunk: Box<dyn Thunk>) -> Self;
    pub fn force(&self) -> ValueResult<Value>;
    pub fn is_realized(&self) -> bool;
}

pub struct CljxPromise {
    pub ready: parking::Event,
    pub value: Mutex<Option<Value>>,
    pub cond: Condvar,
}

pub struct CljxFuture {
    pub ready: parking::Event,
    pub state: Mutex<FutureState>,  // Running | Done(Value) | Failed(Value) | GasExhausted | Interrupted | ...
    // Drop warns about an unobserved Failed/GasExhausted/MemoryLimitExceeded state, and
    // about Interrupted only when CLJRS_WARN_INTERRUPTED_FUTURES=1 (or true/yes).
                                    // | MemoryLimitExceeded(cljrs_gc::MemoryLimitExceeded) | Cancelled
    pub cond: Condvar,
}

impl CljxPromise {
    pub fn new() -> Self;
    pub fn deliver(&self, value: Value);
    pub fn deref_blocking(&self) -> Value;
    pub fn wait_value(&self, timeout: Option<Duration>) -> Option<Value>;
    pub fn is_realized(&self) -> bool;
}
impl CljxFuture {
    pub fn new() -> Self;
    pub fn wait_value(&self, timeout: Option<Duration>) -> ValueResult<Option<Value>>;
    pub fn settled_value(&self) -> Option<ValueResult<Value>>;
    pub fn is_done(&self) -> bool;
    pub fn is_cancelled(&self) -> bool;
    /// Running -> Cancelled, waking waiters; false if it had already settled.
    pub fn cancel(&self) -> bool;
    /// The catchable `Value::Error` every reader of a cancelled future raises.
    pub fn cancelled_error() -> Value;
    pub fn mark_observed(&self);
}

/// Message carried by `CljxFuture::cancelled_error()`.
pub const FUTURE_CANCELLED_MSG: &str = "future was cancelled";

pub struct Agent {
    pub state: Arc<Mutex<Value>>,
    pub error: Arc<Mutex<Option<String>>>,
    pub sender: Mutex<SyncSender<AgentMsg>>,
}
pub type AgentFn = Box<dyn FnOnce(Value) -> Result<Value, String> + Send>;
```

Delay realization uses the same owner checks and cancellation retry behavior as lazy sequences.
Promise and future waits use `ready` notifications inside fibers and Condvar waits outside fibers.
A timeout returns `None`. Settled future errors remain distinct from a timeout.
`settled_value` reads a result without waiting. Settlement and cancellation wake both notification and Condvar consumers.

### `Protocol` / `ProtocolFn` / `MultiFn` (Phase 6)

```rust
pub struct Protocol {
    pub name: Arc<str>,
    pub ns: Arc<str>,
    pub methods: Vec<ProtocolMethod>,
    /// type_tag → { method_name → impl fn }
    pub impls: Mutex<HashMap<Arc<str>, MethodMap>>,
    /// Set by `(defprotocol Name :extend-via-metadata true ...)`; see dispatch
    /// note below.
    pub extend_via_metadata: bool,
    // (private: the type tags of the `reify` forms that implement it)
}
impl Protocol {
    pub fn add_reify_tag(&self, tag: &Arc<str>);
    /// `extends?`: a direct impl or a `reify` form, without the Object fallback.
    pub fn is_extended_by(&self, tag: &str) -> bool;
}

pub struct ProtocolMethod {
    pub name: Arc<str>,
    pub min_arity: usize,
    pub variadic: bool,
}

pub struct ProtocolFn {
    pub protocol: GcPtr<Protocol>,
    pub method_name: Arc<str>,
    pub min_arity: usize,
    pub variadic: bool,
}

pub struct MultiFn {
    pub name: Arc<str>,
    pub dispatch_fn: Value,
    /// pr_str(dispatch-val) → implementation fn
    pub methods: Mutex<HashMap<String, Value>>,
    /// pr_str(dispatch-val) → the dispatch value itself; `apply_value` scans it
    /// with `isa?` when no method matches the key exactly (hierarchy dispatch)
    pub dispatch_vals: Mutex<HashMap<String, Value>>,
    /// pr_str(preferred) → pr_str(over), from `prefer-method`
    pub prefers: Mutex<HashMap<String, Vec<String>>>,
    /// pr_str(preference value) → original value, for `prefers`
    pub preference_vals: Mutex<HashMap<String, Value>>,
    pub default_dispatch: String,  // normally ":default"
    method_cache: Mutex<MultiFnMethodCache>, // generation-tagged resolved keys
}

impl MultiFn {
    pub fn new(name: Arc<str>, dispatch_fn: Value, default_dispatch: String) -> Self;
    pub fn method_generation(&self) -> u64;
    pub fn bump_method_generation(&self);
    pub fn cached_method(
        &self,
        dispatch_key: &str,
        hierarchy_generation: u64,
        method_generation: u64,
    ) -> Option<String>;
    pub fn cache_method(
        &self,
        dispatch_key: String,
        method_key: String,
        hierarchy_generation: u64,
        method_generation: u64,
    );
    /// Test instrumentation; number of physically stored cache entries.
    pub fn cached_method_count(&self) -> usize;
}

/// Phase 10.6 — protocol-dispatch inline-cache invalidation.
/// `bump_protocol_generation()` must follow every mutation of any
/// `Protocol::impls` map (the `extend` builtin / `deftype*` inline impls);
/// `rt_call_ic` (cljrs-compiler) tags each cached dispatch with the
/// generation observed at fill time and re-resolves on mismatch.
pub fn protocol_generation() -> u64;
pub fn bump_protocol_generation();

```

Each method-cache entry is tagged with `Var::binding_generation()` for the
specific hierarchy root and `MultiFn::method_generation()` for the specific
multimethod. A concurrent mutation can leave an entry under an old tag, but
the next lookup clears it before use.

When `Protocol::extend_via_metadata` is set, `apply_value`'s `ProtocolFn` arm
(`cljrs-runtime/src/env/apply.rs`) checks the dispatch value's metadata for an entry
keyed by the exact `ProtocolFn` before falling back to the `impls` type-tag
lookup — see that crate's README for the dispatch order.

### `clone` — isolate copy boundary (Phase B2)

```rust
/// A Send + Sync intermediate representation for cross-isolate transfer.
/// All heap data is owned (no GcPtr); safe to move across thread boundaries.
pub enum SerializedValue { Nil, Bool(bool), Long(i64), /* … */ }

impl SerializedValue {
    /// Estimated heap bytes a deep copy of this value materializes on the
    /// receiver. Telemetry approximation for the metered boundary seam
    /// (`docs/isolate-boundary-plan.md`); Arc-shared payloads count as zero.
    pub fn byte_size(&self) -> usize;
    /// Bytes the serialized message owns while queued (root node plus owned
    /// buffers); the isolate channel's governor charge.  Arc-shared payloads
    /// (SharedAtom, ByteBlob, a var's root cell) count as zero.
    pub fn wire_size(&self) -> usize;
}

/// Reason a value cannot cross an isolate boundary.
pub enum CloneError {
    NotShareable { type_name: &'static str },
    Disconnected,
    /// Realizing a lazy seq was interrupted by fiber cancellation, or ran out
    /// of gas; callers surface these as the uncatchable `ValueError` kinds.
    Cancelled,
    GasExhausted,
    /// The value contains itself through an object array, lazy seq, delay or
    /// mutable record field (issue #517); `type_name` names the re-entered node.
    Cyclic { type_name: &'static str },
    /// A byte-bounded isolate channel has no room for the message.  `bytes`
    /// is a lower bound when the send was refused while still staging.
    Full { bytes: usize, queued: usize, limit: usize },
    /// The wire form would exceed the limit it was staged against; staging
    /// stopped after counting `at_least` bytes.
    TooLarge { at_least: usize, limit: usize },
    /// The strict process governor refused the message's queue charge.
    MemoryLimitExceeded(cljrs_gc::MemoryLimitExceeded),
}

/// The uncatchable `ValueError` for a resource-limit CloneError (cancellation,
/// gas, memory); `None` for ordinary boundary errors.
pub fn resource_value_error(error: &CloneError) -> Option<ValueError>;

/// Convert a Value to SerializedValue.  Returns CloneError for mutable state,
/// closures, native resources, and other non-shareable types.  Object arrays
/// (and forced delays) are copied out under their lock, which is released
/// before elements are serialized, so a lazy element may read or write its own
/// array; the copy is a traced snapshot root.  A cycle through a mutable or
/// lazy node is rejected with `CloneError::Cyclic`; a repeated acyclic
/// reference is copied once per occurrence (aliasing is not preserved).
pub fn serialize(v: &Value) -> Result<SerializedValue, CloneError>;

/// A staged message: its wire form, exact wire size, and the governor
/// charge covering exactly that many bytes.
pub struct StagedMessage { pub value: SerializedValue, pub wire_size: usize, pub charge: MemoryCharge }

/// Serialize within `limit` wire bytes.  Each node's bytes are counted and
/// charged to the governor under `class` *before* it is allocated, so a
/// value whose shared parts expand past `limit` fails with `TooLarge` after
/// at most `limit` bytes of work and allocation (issue #518); a strict
/// refusal fails with `MemoryLimitExceeded`; failures return the charge.
pub fn serialize_staged(v: &Value, limit: usize, class: MemoryClass)
    -> Result<StagedMessage, CloneError>;

/// Allocate a fresh Value in the *current* GC heap from a SerializedValue.
/// Infallible — non-shareable types are rejected at serialize time.
pub fn deserialize(sv: SerializedValue) -> Value;
```

Shareable types: all scalars, strings, BigInt/BigDecimal/Ratio, Symbol/Keyword,
all persistent collections, TypeInstance records, Error chains, primitive and
object arrays, lazy sequences (realized first), WithMeta/Reduced wrappers.

Cross-isolate shared references (Arc passed through, not deep-copied): SharedAtom,
ByteBlob, and Var — a var crosses by sharing its `shared_root` cell, so a value
`def`'d in one isolate is observable by value in another (issue #171). A var
whose current root is non-promotable (closure/resource) is the exception and
returns `CloneError`.

Non-shareable (returns `CloneError`): Atom, Volatile, Promise, Future, Agent
(mutable state); Fn, BoundFn, NativeFn, Macro, ProtocolFn, MultiFn (closures
with isolate-local captures); Namespace, Protocol (global singletons); Resource,
NativeObject (isolate-bound handles); TransientMap/Set/Vector; unforced Delay;
Matcher; Var whose root holds a non-promotable value.

### Dependencies

`cljrs-value` depends on `cljrs-reader` so that `CljxFnArity::body` can store
`Vec<Form>` (unevaluated source bodies for interpreter evaluation and closure
capture).

---

## Features

| Feature | Default | Effect |
|---|---|---|
| `regex-full` | yes | `Value::Pattern` uses the `regex` crate: linear-time matching, full Unicode character classes. |
| `small-regex` | no | `Value::Pattern` uses `regex-lite` instead — roughly a tenth of the code size; `regex-automata`, `regex-syntax` and `aho-corasick` drop out of the build. |
| `no-gc` | no | Forwards `cljrs-gc/no-gc` (region allocation, no tracing GC). |

Exactly one regex engine is compiled in, and `regex-full` wins when both
features are enabled. Cargo features are additive, so that ordering is
deliberate: a build where one dependent asks for `small-regex` and another takes
the default gets the more capable engine rather than a silent semantic
downgrade.

Measured on a stripped release build of the interpreter plus
`clojure.core`/`clojure.string` with `deps` off (`cljrs-stdlib` with
`default-features = false`), swapping the engine takes `.text` from 3.68 MB to
2.89 MB and the binary from 5.77 MB to 4.10 MB.

`small-regex` is a **behaviour** change as well as a size one — `regex-lite` has
no Unicode character classes (`\w`, `\d`, `[[:alpha:]]` and friends are ASCII
only) and is materially slower on pathological patterns. `re-find`/`re-matches`/
`re-seq` over short strings, which is what most Clojure code does with regexes,
are unaffected in behaviour.

Because `regex-full` wins ties, selecting the small engine means turning default
features off on every workspace crate you depend on **directly**. Cargo unions
features across all edges to a package, so an edge left at its defaults re-enables
`regex-full` for the whole graph — and a second, direct dependency declaration
cannot switch it off again. Every workspace crate therefore takes its own internal
dependencies with default features off and re-exports both features, so one
`default-features = false` at your edge is enough:

```toml
[dependencies]
# interpreter + clojure.core/clojure.string, no git dependency support
cljrs-stdlib = { version = "0.1", default-features = false, features = ["small-regex"] }
```

One crate left at its defaults anywhere in the graph puts `regex` back — the same
unification caveat that applies to `cljrs-runtime`'s `deps` feature. And `deps`
itself has to be off for the swap to pay: `cljrs-project/vcs` pulls `regex` in
through `pgp`, so an embedding that resolves git-hosted dependencies links the
full engine no matter what this feature says. Every crate that re-exports the regex pair also
re-exports `deps` for that reason.

The one crate where the swap cannot pay is the CLI: `cljrs` depends on
`cljrs-project` with `vcs`/`vcs-net`/`ssh` unconditionally, so `pgp` — and with it
`regex` — is always in that binary.

## Realization errors in Rust traits

`realization::catch<T>(operation: impl FnOnce() -> T) -> Result<T, String>`
reports lazy realization errors from equality, hashing, and formatting.
These traits stop immediately on an error through a private unwind payload.
The boundary catches only that payload. Ordinary panics and fiber cancellation continue unwinding.
`NativeFn::new` and `NativeFn::with_closure` convert these errors to `ValueError::Other`.
The evaluator and compiler ABI also install realization boundaries.
Rust embedders can use `realization::catch(|| format!("{value}"))` for fallible printing.

`realization::resume_exhausted` starts an unwind when a Rust trait cannot
return an error. `realization::catch_value` catches this unwind and returns
`ValueError::GasExhausted`.

`realization::with_work(charge, operation)` installs a traversal checkpoint
for the duration of an operation. The operation must support a safe unwind.
The `charge` function must return a status without unwinding. The runtime
suspends the current traversal checkpoint during a lazy sequence callback.

`realization::check_stack()` fails through the same payload when the running fiber is within
`cljrs_gc::fiber::NATIVE_STACK_MARGIN` of its guard page. `Value`'s `PartialEq`, `ClojureHash`,
`Ord`, and `pr_str` call it on entry, so printing, comparing, or hashing deeply nested data on a
fiber throws a catchable "stack overflow in native code" error instead of hitting the guard page.
It is a no-op off a fiber.

`realization::is_inert(&Value) -> bool` identifies scalar values whose equality, hash, and display cannot run user code.
Transient maps and sets use in-place updates and direct lookups while all keys meet this condition.
Other operations compute from traced snapshots outside their locks.
An update retries if another computation changes the collection during realization.
A failed realization does not change or poison a transient collection.

Snapshots use stable host storage and the per-mutator `SNAPSHOT_ROOTS` shadow stack.
They create no managed boxes. `collections::trace_snapshots(&mut MarkVisitor)` traces the active snapshots for runtime collectors.
Detached mutator states trace snapshots in suspended fibers.
Object-array hashing copies its vector once. Transient-vector hashing shares the existing persistent vector storage.

## Native blocking adapters

`NativeFn` has an optional `blocking_func: Option<NativeFnFunc>` field.
`NativeFn::new` and `NativeFn::with_closure` leave this field empty.
Compiled Clojure closures also leave it empty.

`NativeFn::with_blocking(name, arity, func, blocking_func) -> NativeFn`
registers separate ordinary and blocking adapters.
Both adapters take `&[Value]` and return `ValueResult<Value>` on the isolate.
The blocking adapter must convert inputs before it offloads owned Rust work.
It must convert results after the worker returns.

`NativeFn::call_blocking(&self, args: &[Value]) -> ValueResult<Value>`
checks arity and rejects a missing adapter before execution.
Typed interop exports install an adapter that enforces `Send + 'static` for worker inputs and outputs.
Ordinary `func` calls retain their original behavior.

## Consuming native functions

`NativeFn` also has an optional `consuming_func: Option<NativeConsumingFn>` field,
where `NativeConsumingFn = Arc<dyn Fn(&mut [Value]) -> ValueResult<Value>>`.
Every other constructor leaves it empty; struct literals must set it (usually `None`).

`NativeFn::consuming(name, arity, func: fn(&mut [Value]) -> ValueResult<Value>) -> NativeFn`
registers a function that may take ownership of argument slots. A caller that owns a
fixed, GC-rooted argument buffer (the runtime's `apply_value`) lends it mutably; the
callee may move a value into storage it roots itself and leave `Value::Nil` behind, so
the caller's frame stops pinning it (core `reduce` retires its collection so a consumed
lazy prefix is collectable). The slice cannot be resized, so the caller's root stays
valid. `func` is a borrowing adapter that copies the arguments first; there the caller's
own slots keep everything alive. The property travels with the function object, so
aliases keep it.

In `no-gc` builds, `publish::publish_value` retains backing scopes at explicit program-lifetime boundaries.
All values preserve identity and laziness; publication does not serialize them.
`publish::publish_return(value)` transfers results into the caller or its active `ReadScope`.
The evaluator publishes only its final escaping result after that read scope ends.
Recur values use a replaceable trampoline lease.

`publish::prepare_for_owner(value, &AllocationOwner) -> (Value, ValueLease)` prepares replaceable payloads for cells and channels.
Ordinary replaceable stores keep their collection wrappers and structural sharing.
Definition relocation preserves logical identity and shared aliases.
Small strings, UUIDs, BigInts, and ratios can move into compact arenas while keeping their logical identity.
Other live payloads retain their source arenas, including other allocations in those arenas.
Replacing or consuming the payload releases that ownership after its last reader finishes.
Permanent destinations own their current payload lease. Regional destinations use counted, replaceable ownership edges and cache weak snapshots.
Ownership tracing records mutable container scopes without snapshotting their current contents.
Namespace bindings, protocol implementations, and channel entries retain their contents through their own destination ownership.
`ValueLease` implements `Default` and `Debug`.
Its `snapshot() -> RegionLease` method acquires temporary ownership without another value traversal.
Its `protect_current()` method transfers that cached ownership into the caller.

Atoms, volatiles, and Var roots use this shared preparation path, including initial values and replacements.
Atom metadata, validators, and watch callbacks have independent replaceable leases. Var metadata and watches do too.
Use `add_watch` and `remove_watch` to maintain ownership; direct mutation of the public watch vector bypasses these barriers.
Reads reuse cached leases. Their cost depends on the number of backing scopes, without traversal of collection elements.
Returned updates acquire caller ownership before the cell can replace its payload.
`Atom::snapshot()` and `Volatile::snapshot()` return `publish::ValueSnapshot` for callbacks and watches.
This snapshot exposes `value: Value` and keeps its no-GC backing scopes alive until drop.
Its `protect_current()` method transfers ownership to the caller. Native GC callers still require normal value roots across collections.

`Atom::compare_and_set(&self, expected: &Value, value: Value) -> bool` matches by identity (`Value::identical`, Clojure's `compareAndSet` contract), so it never runs user code or realizes lazy values under the atom's lock; a non-identical snapshot is rejected before publication.
The public `value` field remains available for compatibility. Direct writes bypass ownership preparation.
Use `reset`, `compare_and_set`, or `Var::bind` for writes.
Scalar vectors maintain a summary so ownership tracing skips their elements.
Unobserved future failures warn on drop, including resource failures. Internal thread delivery futures count as observed.
Bounded invocations retain their original allocation rules.

`NativeFn::shape: Option<Arc<CompiledShape>>` is set on a compiled Clojure
closure (IR, JIT or AOT) so that `apply` can choose an arity without realizing
its whole argument seq; struct literals for Rust callables set it to `None`.
`CompiledShape { max_fixed: Option<usize>, variadic: Option<(usize, NativeFnFunc)> }`
holds the widest fixed arity, and the variadic arity's required count with an
entry point that takes `(fixed…, rest)`.

`NativeFn::captures: Arc<[Value]>` records managed values retained by a Rust callable.
`NativeFn::diagnostic_id: cljrs_gc::fiber::NativeDiagnosticId` caches the function's
watchdog name id; struct literals set it to `Default::default()`.
The callable and tracer share one immutable allocation. Compiled and IR adapters use the same capture slice.
For struct literals, convert an existing capture vector with `.into()`.

`NativeFn::with_captures(name, arity, captures, func) -> NativeFn` declares managed
captures at construction. The callback receives `(&[Value], &[Value])` for captures
and call arguments. The callback shares the declared capture slice.
Keep the public capture handle unchanged after construction. `with_closure` is for Rust callables without managed captures.
The interop registration helpers require `Send + Sync` host closures, which cannot
capture isolate-local Values. Transaction host wrappers capture serialized host APIs.

`CljxFuture::new_local()` records the executor thread. A pending local future
rejects synchronous carrier dereference with a catchable error. `CljxFuture::new()`
retains blocking behavior for manual futures and producers on another thread.


### Borrowed values and field ownership

`Value::identical(&self, other: &Value) -> bool` implements Clojure identity for every execution tier.
Immutable relocation preserves logical identity, including collection aliases. Mutable objects retain their original allocation.
`UuidValue` also implements `Clone`.

`Var::snapshot() -> Option<publish::ValueSnapshot>` owns a root snapshot under no-GC.
Atom and volatile snapshots have the same ownership contract.
Use snapshots for Rust code that needs values across replacement without a read scope.
For borrowed `deref`, metadata, validator, and watch reads, keep a `region::ReadScope` alive while using the values.
Unscoped no-GC host reads receive program-lifetime ownership. Use scopes or snapshots for bounded retention.
Native GC callers must continue to register GC roots.

`Atom::add_watch(key: Value, callback: Value)` and `Var::add_watch` retain callback ownership.
Their `remove_watch(key: &Value)` methods release removed ownership.
`Atom::protect_watches()` and `Var::protect_watches()` borrow the cached watch values for callback delivery.
`ValueLease::for_values(values: &[Value], owner: &AllocationOwner) -> ValueLease` prepares a shared field policy.
`ValueLease::protect_read()` borrows cached backing scopes into the caller's scope or allocation destination.

`publish::publish_for_slot(value: Value, address: usize, slot: usize) -> Value` replaces one indexed field's lease.
`publish_for_named_slot(value: Value, address: usize, slot: String) -> Value` supports named fields such as protocol methods.
`publish_for_owner` uses indexed slot zero for a single-field container.
`publish::read_slot(address: usize, slot: usize)` protects a cached field value for its reader.
`publish::clear_slots(address: usize)` releases fields at object destruction.
Native GC builds use the ordinary promotion barrier for these stores.

Arrays, transients, lazy cells, delays, promises, and futures maintain independent no-GC field ownership.
Initial managed allocation invokes `Trace::init_ownership`; ordinary ownership tracing skips these mutable contents.
Collection snapshots own their backing leases during operations that can park or mutate the original collection.
Native containers that store managed values must use the same publication and read barriers.


`publish::read_named_slot(address: usize, slot: String)` borrows a named cached field.
`MultiFn::method(key: &str) -> Option<Value>` borrows a registered implementation before returning it.
Multimethod implementations cache ownership beside their method entries. Dispatch and preference values use independent named slots.
Replacing or removing a method releases its lease after existing readers finish.

### Definition and transient ownership

No-GC definition stores compact small immutable data and metadata.
Compaction stops at 128 values or 32 levels. Large strings and numeric leaves keep their existing storage.
Already compact or static objects are reused. The compact arena is created only when a copy is needed.
Larger collections retain structural sharing and acquire leases without a rebuild.
The packer preserves logical identities and shared aliases. It does not force lazy values or clone mutable cells.
Interpreted function, atom, lazy-cell, delay, and multimethod roots use separate small regions.
Atoms establish their payload ownership after managed allocation.
Opaque captures retain their actual backing regions.

`Value::Reduced(Arc<Value>)` and `Value::WithMeta(Arc<Value>, Arc<Value>)` share wrapper identity across clones.
`Value::identical` handles every boxed variant, including arrays, wrappers, transients, and errors.

`TransientVector::from_persistent(vector: &PersistentVector) -> Self` shares the trie and its scalar summary.
Managed transient conversion shares initial data and captures its ownership once, without initial per-element slots.
Later publication and returns reuse that cached ownership without tracing the initial collection.
Writes acquire slots lazily. Maps and sets reuse their insertion sequence IDs for those slots.
Key hashing stays in the existing realization-safe mutation path.
Managed `persistent!` borrows the containing region. Rust stack containers protect the returned graph instead.
This fallback permits those results to outlive the temporary container.

`Protocol::set_implementation(tag: Arc<str>, method: Arc<str>, value: Value)` installs an implementation and its ownership cache. `Protocol::lookup_implementation(tag: &str, method: &str)` resolves a method, with a non-nil Object fallback, and `Protocol::implements_type(tag: &str)` checks type support using the same fallback.
`Protocol::protect_implementation(tag: &str, method: &str)` borrows the cache without formatting a key.
`MultiFn::set_method(key: String, value: Value)` and `remove_method(key: &str) -> bool` maintain method ownership.
Use these methods when modifying managed implementation tables.
`MultiFn::method` reads its cache beside the method table.
`ValueLease::publish_return()` transfers an update result explicitly.
Repeated cached reads reuse the caller's lease set without allocating another snapshot.

Definition packing has a fixed work and depth bound. Other replaceable stores preserve collection sharing.
After an implementation-table update batch, use the existing protocol or multimethod generation invalidation API.

Exception tracing includes data maps, causes, and managed thrown payloads.
These fields can retain independent backing regions.

Immutable collections and closures cache their backing ownership after the first publication walk.
Repeated captures of a shared graph stop at its cached root.
Var root reads acquire leases once per scope epoch and binding generation.
Rebinding and scope changes invalidate the read cache.
