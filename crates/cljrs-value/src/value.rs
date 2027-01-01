use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use crate::collections::{
    PersistentArrayMap, PersistentHashMap, PersistentHashSet, PersistentList, PersistentQueue,
    PersistentVector, SortedMap, SortedSet, TransientMap, TransientSet, TransientVector,
};
use crate::error::{ExceptionInfo, ValueError};
use crate::hash::{
    ClojureHash, hash_combine_ordered, hash_combine_unordered, hash_i64, hash_string, hash_u128,
};
use crate::keyword::Keyword;
use crate::regex::{Matcher, Pattern};
use crate::resource::ResourceHandle;
use crate::shared::{ByteBlob, SharedAtom};
use crate::symbol::Symbol;
use crate::types::{
    Agent, Atom, BoundFn, ChunkedCons, CljxCons, CljxFn, CljxFuture, CljxPromise, Delay, LazySeq,
    MultiFn, Namespace, NativeFn, Protocol, ProtocolFn, Var, Volatile,
};
use cljrs_gc::{GcPtr, MarkVisitor, Trace};
use num_bigint::BigInt;
use num_traits::ToPrimitive;

/// A GC-traced mutable array of Values (backs `object-array`).
#[derive(Debug)]
pub struct ObjectArray(pub Mutex<Vec<Value>>);

impl ObjectArray {
    pub fn new(v: Vec<Value>) -> Self {
        Self(Mutex::new(v))
    }
}

impl Drop for ObjectArray {
    fn drop(&mut self) {
        crate::publish::clear_slots(self as *const _ as usize);
    }
}
impl Trace for ObjectArray {
    #[cfg(feature = "no-gc")]
    fn init_ownership(&self) {
        for (index, value) in self.0.lock().unwrap().iter().enumerate() {
            let lease = cljrs_gc::region::RegionLease::for_value(value);
            cljrs_gc::region::AllocationOwner::for_address(self as *const _ as usize).set_slot(
                self as *const _ as usize,
                index,
                &lease,
            );
        }
    }
    #[cfg(feature = "no-gc")]
    fn trace(&self, _: &mut MarkVisitor) {}
    #[cfg(not(feature = "no-gc"))]
    fn trace(&self, visitor: &mut MarkVisitor) {
        for value in self.0.lock().unwrap().iter() {
            value.trace(visitor);
        }
    }

    fn gc_size_extra(&self) -> usize {
        let guard = self.0.lock().unwrap();
        guard.capacity() * std::mem::size_of::<Value>()
    }
}

/// Heap representation of a UUID's 128-bit value.
///
/// UUID equality is value-based, while `identical?` compares the containing
/// `GcPtr`; keeping the bits in a traced leaf provides both semantics.
#[derive(Clone, Debug)]
pub struct UuidValue(pub u128);

impl Trace for UuidValue {
    fn trace(&self, _: &mut MarkVisitor) {}
}

/// The central runtime type: every Clojure value is a `Value`.
///
/// Small scalars (`Nil`, `Bool`, `Long`, `Double`, `Char`) are stored inline.
/// All heap-allocated types go behind `GcPtr` so that `clone()` is O(1).
#[derive(Clone, Debug)]
pub enum Value {
    // ── Scalars ───────────────────────────────────────────────────────────────
    Nil,
    Bool(bool),
    Long(i64),
    Double(f64),
    BigInt(GcPtr<BigInt>),
    BigDecimal(GcPtr<bigdecimal::BigDecimal>),
    Ratio(GcPtr<num_rational::Ratio<BigInt>>),
    Char(char),
    Str(GcPtr<String>),
    Uuid(GcPtr<UuidValue>),
    Pattern(GcPtr<Pattern>),
    Matcher(GcPtr<Matcher>),

    // ── Identifiers ───────────────────────────────────────────────────────────
    Symbol(GcPtr<Symbol>),
    Keyword(GcPtr<Keyword>),

    // ── Collections ───────────────────────────────────────────────────────────
    List(GcPtr<PersistentList>),
    Vector(GcPtr<PersistentVector>),
    /// Small maps (≤8 entries) are stored as an ArrayMap; larger ones as a HashMap.
    /// Also contains sorted map.
    Map(MapValue),
    Set(SetValue),
    Queue(GcPtr<PersistentQueue>),

    // Transients
    TransientMap(GcPtr<TransientMap>),
    TransientSet(GcPtr<TransientSet>),
    TransientVector(GcPtr<TransientVector>),

    // Arrays
    IntArray(GcPtr<Mutex<Vec<i32>>>),
    LongArray(GcPtr<Mutex<Vec<i64>>>),
    ShortArray(GcPtr<Mutex<Vec<i16>>>),
    ByteArray(GcPtr<Mutex<Vec<i8>>>),
    FloatArray(GcPtr<Mutex<Vec<f32>>>),
    DoubleArray(GcPtr<Mutex<Vec<f64>>>),
    BooleanArray(GcPtr<Mutex<Vec<bool>>>),
    CharArray(GcPtr<Mutex<Vec<char>>>),
    ObjectArray(GcPtr<ObjectArray>),

    // ── Functions ─────────────────────────────────────────────────────────────
    NativeFunction(GcPtr<NativeFn>),
    Fn(GcPtr<CljxFn>),
    Macro(GcPtr<CljxFn>),
    BoundFn(GcPtr<BoundFn>),

    // ── Mutable state ─────────────────────────────────────────────────────────
    Var(GcPtr<Var>),
    Atom(GcPtr<Atom>),
    /// Cross-isolate mutable reference backed by `Arc<ArcSwap<SharedSlot>>`.
    /// Unlike `Atom`, a `SharedAtom` can cross the isolate boundary (the `Arc`
    /// is cloned, not deep-copied) and its contents are lock-free CAS-swapped.
    SharedAtom(std::sync::Arc<SharedAtom>),
    /// Immutable refcounted byte buffer (the BEAM off-heap-binary trick).
    /// Shared without copy across the isolate boundary; refcount drops to zero
    /// only when every isolate releases its reference.
    ByteBlob(std::sync::Arc<ByteBlob>),

    // ── Reduced (early termination sentinel for reduce/transduce) ───────────
    Reduced(Arc<Value>),

    // ── Other ─────────────────────────────────────────────────────────────────
    Namespace(GcPtr<Namespace>),

    // ── Lazy sequences ────────────────────────────────────────────────────────
    /// A deferred sequence cell — realized at most once.
    LazySeq(GcPtr<LazySeq>),
    /// A realized cons cell whose tail may itself be lazy.
    Cons(GcPtr<CljxCons>),
    /// A view into a realized array chunk, followed by the rest of the seq.
    ChunkedCons(GcPtr<ChunkedCons>),

    // ── Protocols & Multimethods ──────────────────────────────────────────────
    Protocol(GcPtr<Protocol>),
    ProtocolFn(GcPtr<ProtocolFn>),
    MultiFn(GcPtr<MultiFn>),

    // ── Concurrency primitives ────────────────────────────────────────────────
    Volatile(GcPtr<Volatile>),
    Delay(GcPtr<Delay>),
    Promise(GcPtr<CljxPromise>),
    Future(GcPtr<CljxFuture>),
    Agent(GcPtr<Agent>),

    // ── Records / reify instances ─────────────────────────────────────────────
    TypeInstance(GcPtr<TypeInstance>),

    // ── Native Rust objects (GcPtr-managed, for interop) ─────────────────────
    NativeObject(GcPtr<crate::native_object::NativeObjectBox>),

    // ── I/O resources (Arc-ref-counted, NOT GcPtr) ───────────────────────────
    Resource(ResourceHandle),

    // ── Metadata wrapper ─────────────────────────────────────────────────────
    /// A value with attached metadata. Transparent for equality, hashing, display.
    WithMeta(Arc<Value>, Arc<Value>),

    // Errors
    Error(GcPtr<ExceptionInfo>),
}

/// A map value: either a small array-map or a HAMT-based hash-map.
#[derive(Clone, Debug)]
pub enum MapValue {
    Array(GcPtr<PersistentArrayMap>),
    Hash(GcPtr<PersistentHashMap>),
    Sorted(GcPtr<SortedMap>),
}

impl MapValue {
    pub fn empty() -> Self {
        MapValue::Array(GcPtr::new(PersistentArrayMap::empty()))
    }

    /// Build a map from pre-evaluated key-value pairs.
    ///
    /// Chooses the optimal representation based on size: ArrayMap for small
    /// maps (≤8 entries), HashTrieMap for larger ones. This avoids N
    /// intermediate allocations that `empty() + assoc + assoc + ...` would
    /// create.
    pub fn from_pairs(pairs: Vec<(Value, Value)>) -> Self {
        use crate::collections::array_map::AssocResult;

        // Check for duplicates by building through assoc (last wins).
        match PersistentArrayMap::from_pairs(pairs) {
            AssocResult::Array(m) => MapValue::Array(GcPtr::new(m)),
            AssocResult::Promote(pairs) => {
                MapValue::Hash(GcPtr::new(PersistentHashMap::from_pairs(pairs)))
            }
        }
    }

    /// Build a map from a flat evaluated entries vector `[k0, v0, k1, v1, ...]`.
    ///
    /// Similar to `from_pairs` but takes flat key-value entries. Handles
    /// duplicate keys (last wins via assoc). Avoids intermediate allocations.
    pub fn from_flat_entries(entries: Vec<Value>) -> Self {
        debug_assert!(entries.len().is_multiple_of(2));
        // We need to handle duplicate keys, so build through assoc.
        let pairs: Vec<(Value, Value)> = entries
            .chunks(2)
            .map(|chunk| (chunk[0].clone(), chunk[1].clone()))
            .collect();
        Self::from_pairs(pairs)
    }

    pub fn get(&self, key: &Value) -> Option<Value> {
        match self {
            MapValue::Array(m) => m.get().get(key).cloned(),
            MapValue::Hash(m) => m.get().get(key).cloned(),
            MapValue::Sorted(m) => m.get().get(key).cloned(),
        }
    }

    pub fn count(&self) -> usize {
        match self {
            MapValue::Array(m) => m.get().count(),
            MapValue::Hash(m) => m.get().count(),
            MapValue::Sorted(m) => m.get().count(),
        }
    }

    pub fn assoc(&self, k: Value, v: Value) -> Self {
        match self {
            MapValue::Array(m) => match m.get().assoc(k, v) {
                crate::collections::array_map::AssocResult::Array(new_m) => {
                    MapValue::Array(GcPtr::new(new_m))
                }
                crate::collections::array_map::AssocResult::Promote(pairs) => {
                    let hm = PersistentHashMap::from_pairs(pairs);
                    MapValue::Hash(GcPtr::new(hm))
                }
            },
            MapValue::Hash(m) => MapValue::Hash(GcPtr::new(m.get().assoc(k, v))),
            MapValue::Sorted(m) => MapValue::Sorted(GcPtr::new(m.get().assoc(k, v))),
        }
    }

    /// Like [`MapValue::assoc`], but a sorted map reports a key that cannot
    /// be compared with its keys as an error instead of ignoring it.
    pub fn try_assoc(&self, k: Value, v: Value) -> crate::error::ValueResult<Self> {
        match self {
            MapValue::Sorted(m) => Ok(MapValue::Sorted(GcPtr::new(m.get().try_assoc(k, v)?))),
            _ => Ok(self.assoc(k, v)),
        }
    }

    pub fn dissoc(&self, key: &Value) -> Self {
        match self {
            MapValue::Array(m) => MapValue::Array(GcPtr::new(m.get().dissoc(key))),
            MapValue::Hash(m) => MapValue::Hash(GcPtr::new(m.get().dissoc(key))),
            MapValue::Sorted(m) => MapValue::Sorted(GcPtr::new(m.get().dissoc(key))),
        }
    }

    pub fn contains_key(&self, key: &Value) -> bool {
        match self {
            MapValue::Array(m) => m.get().contains_key(key),
            MapValue::Hash(m) => m.get().contains_key(key),
            MapValue::Sorted(m) => m.get().contains_key(key),
        }
    }

    /// Iterate over all `(key, value)` pairs.
    pub fn for_each<F: FnMut(&Value, &Value)>(&self, mut f: F) {
        match self {
            MapValue::Array(m) => {
                for (k, v) in m.get().iter() {
                    f(k, v);
                }
            }
            MapValue::Hash(m) => {
                for (k, v) in m.get().iter() {
                    f(k, v);
                }
            }
            MapValue::Sorted(m) => {
                for (k, v) in m.get().iter() {
                    f(k, v);
                }
            }
        }
    }

    /// Iterate over key/value pairs.
    pub fn iter(&self) -> Box<dyn Iterator<Item = (&Value, &Value)> + '_> {
        match self {
            MapValue::Array(m) => Box::new(m.get().iter()),
            MapValue::Hash(m) => Box::new(m.get().iter()),
            MapValue::Sorted(m) => Box::new(m.get().iter()),
        }
    }
}

/// A set value, either a hash set or a sorted set.
#[derive(Clone, Debug)]
pub enum SetValue {
    Hash(GcPtr<PersistentHashSet>),
    Sorted(GcPtr<SortedSet>),
}

impl SetValue {
    pub fn empty() -> Self {
        Self::Hash(GcPtr::new(PersistentHashSet::empty()))
    }

    pub fn count(&self) -> usize {
        match self {
            SetValue::Hash(m) => m.get().count(),
            SetValue::Sorted(m) => m.get().count(),
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            SetValue::Hash(m) => m.get().is_empty(),
            SetValue::Sorted(m) => m.get().is_empty(),
        }
    }

    pub fn contains(&self, key: &Value) -> bool {
        match self {
            SetValue::Hash(m) => m.get().contains(key),
            SetValue::Sorted(m) => m.get().contains(key),
        }
    }

    pub fn conj(&self, value: Value) -> Self {
        match self {
            SetValue::Hash(m) => SetValue::Hash(GcPtr::new(m.get().conj(value))),
            SetValue::Sorted(m) => SetValue::Sorted(GcPtr::new(m.get().conj(value))),
        }
    }

    /// Like [`SetValue::conj`], but a sorted set reports an element that
    /// cannot be compared with its elements as an error instead of ignoring it.
    pub fn try_conj(&self, value: Value) -> crate::error::ValueResult<Self> {
        match self {
            SetValue::Sorted(m) => Ok(SetValue::Sorted(GcPtr::new(m.get().try_conj(value)?))),
            _ => Ok(self.conj(value)),
        }
    }

    /// Like [`SetValue::conj_mut`], but fallible for sorted sets.
    pub fn try_conj_mut(&mut self, value: Value) -> crate::error::ValueResult<&mut Self> {
        if let SetValue::Sorted(s) = self {
            s.get_mut().try_conj_mut(value)?;
            return Ok(self);
        }
        Ok(self.conj_mut(value))
    }

    pub fn conj_mut(&mut self, value: Value) -> &mut Self {
        match self {
            SetValue::Hash(m) => {
                m.get_mut().conj_mut(value);
            }
            SetValue::Sorted(s) => {
                s.get_mut().conj_mut(value);
            }
        }
        self
    }

    pub fn disj(&self, value: &Value) -> Self {
        match self {
            SetValue::Hash(m) => SetValue::Hash(GcPtr::new(m.get().disj(value))),
            SetValue::Sorted(m) => SetValue::Sorted(GcPtr::new(m.get().disj(value))),
        }
    }

    pub fn iter(&self) -> Box<dyn Iterator<Item = &Value> + '_> {
        match self {
            SetValue::Hash(s) => Box::new(s.get().iter()),
            SetValue::Sorted(s) => Box::new(s.get().iter()),
        }
    }
}

impl cljrs_gc::Trace for SetValue {
    fn trace(&self, visitor: &mut cljrs_gc::MarkVisitor) {
        use cljrs_gc::GcVisitor as _;
        match self {
            SetValue::Hash(s) => visitor.visit(s),
            SetValue::Sorted(s) => visitor.visit(s),
        }
    }
}

// ── Equality ──────────────────────────────────────────────────────────────────

impl Eq for Value {}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        crate::realization::check_work();
        crate::realization::check_stack();
        // Strip metadata — it is ignored for equality in Clojure.
        if let Value::WithMeta(inner, _) = self {
            return inner.as_ref() == other;
        }
        if let Value::WithMeta(inner, _) = other {
            return self == inner.as_ref();
        }
        // Unwrap Reduced for equality.
        if let Value::Reduced(inner) = self {
            return inner.as_ref() == other;
        }
        if let Value::Reduced(inner) = other {
            return self == inner.as_ref();
        }
        // Identity shortcut: same GcPtr → equal without realizing.
        // Required for infinite lazy seqs: (let [r (range)] (= r r)) must not hang.
        if let (Value::LazySeq(a), Value::LazySeq(b)) = (self, other)
            && GcPtr::ptr_eq(a, b)
        {
            return true;
        }
        // Realize lazy sequences before comparing.
        // A lazy-seq that realizes to nil is an *empty sequence*: it equals any
        // empty sequential collection, but never `nil` itself (matching Clojure,
        // where `(= (lazy-seq nil) nil)` is false). Keeping it unequal to nil
        // preserves transitivity, since `(= nil [])` is false.
        if let Value::LazySeq(ls) = self {
            let realized = crate::realization::for_trait(ls.get());
            if realized == Value::Nil {
                return other.is_sequential() && value_to_seq_vec(other).is_empty();
            }
            return realized == *other;
        }
        if let Value::LazySeq(ls) = other {
            let realized = crate::realization::for_trait(ls.get());
            if realized == Value::Nil {
                return self.is_sequential() && value_to_seq_vec(self).is_empty();
            }
            return *self == realized;
        }
        match (self, other) {
            (Value::Nil, Value::Nil) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            // Numeric cross-type equality.
            (Value::Long(a), Value::Long(b)) => a == b,
            (Value::Long(a), Value::BigInt(b)) => BigInt::from(*a) == *b.get(),
            (Value::BigInt(a), Value::Long(b)) => *a.get() == BigInt::from(*b),
            (Value::BigInt(a), Value::BigInt(b)) => a.get() == b.get(),
            (Value::Double(a), Value::Double(b)) => a == b, // NaN != NaN
            // Integer-valued representations (Long, BigInt, whole Double) are
            // compared by *exact* mathematical value, so `=` stays transitive
            // across all three (issue #511). No float rounding is involved.
            (Value::Long(a), Value::Double(b)) => b.fract() == 0.0 && b.to_i64() == Some(*a),
            (Value::Double(a), Value::Long(b)) => a.fract() == 0.0 && a.to_i64() == Some(*b),
            (Value::BigInt(a), Value::Double(b)) => {
                whole_f64_to_bigint(*b).as_ref() == Some(a.get())
            }
            (Value::Double(a), Value::BigInt(b)) => {
                whole_f64_to_bigint(*a).as_ref() == Some(b.get())
            }
            (Value::BigDecimal(a), Value::BigDecimal(b)) => a.get() == b.get(),
            (Value::Ratio(a), Value::Ratio(b)) => a.get() == b.get(),
            (Value::Char(a), Value::Char(b)) => a == b,
            (Value::Str(a), Value::Str(b)) => a.get() == b.get(),
            (Value::Symbol(a), Value::Symbol(b)) => a.get() == b.get(),
            (Value::Keyword(a), Value::Keyword(b)) => a.get() == b.get(),
            // Collection equality.
            (Value::List(a), Value::List(b)) => a.get() == b.get(),
            (Value::Vector(a), Value::Vector(b)) => a.get() == b.get(),
            (Value::Set(a), Value::Set(b)) => sets_equal(a, b),
            (Value::Queue(a), Value::Queue(b)) => a.get() == b.get(),
            (Value::Map(a), Value::Map(b)) => maps_equal(a, b),
            // Sequential cross-type equality: '(1 2) == [1 2].
            (Value::List(_), Value::Vector(_)) | (Value::Vector(_), Value::List(_)) => {
                seq_equal(self, other)
            }
            // Cons cells: compare element by element.
            (Value::Cons(_) | Value::ChunkedCons(_), _)
            | (_, Value::Cons(_) | Value::ChunkedCons(_)) => seq_equal(self, other),
            // Pointer equality for functions.
            (Value::Fn(a), Value::Fn(b)) => std::ptr::eq(a.get() as *const _, b.get() as *const _),
            (Value::Macro(a), Value::Macro(b)) => {
                std::ptr::eq(a.get() as *const _, b.get() as *const _)
            }
            (Value::NativeFunction(a), Value::NativeFunction(b)) => {
                std::ptr::eq(a.get() as *const _, b.get() as *const _)
            }
            // Pointer equality for protocol/multimethod objects.
            (Value::Protocol(a), Value::Protocol(b)) => {
                std::ptr::eq(a.get() as *const _, b.get() as *const _)
            }
            (Value::ProtocolFn(a), Value::ProtocolFn(b)) => {
                std::ptr::eq(a.get() as *const _, b.get() as *const _)
            }
            (Value::MultiFn(a), Value::MultiFn(b)) => {
                std::ptr::eq(a.get() as *const _, b.get() as *const _)
            }
            // Pointer equality for concurrency primitives.
            (Value::Volatile(a), Value::Volatile(b)) => {
                std::ptr::eq(a.get() as *const _, b.get() as *const _)
            }
            (Value::Delay(a), Value::Delay(b)) => {
                std::ptr::eq(a.get() as *const _, b.get() as *const _)
            }
            (Value::Promise(a), Value::Promise(b)) => {
                std::ptr::eq(a.get() as *const _, b.get() as *const _)
            }
            (Value::Future(a), Value::Future(b)) => {
                std::ptr::eq(a.get() as *const _, b.get() as *const _)
            }
            (Value::Agent(a), Value::Agent(b)) => {
                std::ptr::eq(a.get() as *const _, b.get() as *const _)
            }
            (Value::Atom(a), Value::Atom(b)) => {
                std::ptr::eq(a.get() as *const _, b.get() as *const _)
            }
            (Value::Var(a), Value::Var(b)) => {
                std::ptr::eq(a.get() as *const _, b.get() as *const _)
            }
            (Value::Namespace(a), Value::Namespace(b)) => {
                std::ptr::eq(a.get() as *const _, b.get() as *const _)
            }
            // UUID equality: same u128 value.
            (Value::Uuid(a), Value::Uuid(b)) => a.get().0 == b.get().0,
            // Regex pattern equality: compare source string (matches Clojure JVM behavior
            // where two patterns are equal iff their source strings are equal).
            (Value::Pattern(a), Value::Pattern(b)) => a.get().as_str() == b.get().as_str(),
            // NativeObject equality: pointer identity.
            (Value::NativeObject(a), Value::NativeObject(b)) => {
                std::ptr::eq(a.get() as *const _, b.get() as *const _)
            }
            // Resource equality: pointer identity.
            (Value::Resource(a), Value::Resource(b)) => Arc::ptr_eq(&a.0, &b.0),
            // Record equality: same tag and same fields. A reify instance
            // equals only itself.
            (Value::TypeInstance(a), Value::TypeInstance(b)) => {
                let (a, b) = (a.get(), b.get());
                match (&a.methods, &b.methods) {
                    (None, None) => a.type_tag == b.type_tag && maps_equal(&a.fields, &b.fields),
                    (Some(a), Some(b)) => std::ptr::eq(a.identity(), b.identity()),
                    _ => false,
                }
            }
            (Value::Error(a), Value::Error(b)) => {
                std::ptr::eq(a.get() as *const _, b.get() as *const _)
            }
            // SharedAtom: pointer identity (same Arc → same atom).
            (Value::SharedAtom(a), Value::SharedAtom(b)) => Arc::ptr_eq(a, b),
            // ByteBlob: pointer identity (same Arc → same underlying buffer).
            (Value::ByteBlob(a), Value::ByteBlob(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// Exact conversion of a finite, whole-number `f64` to a `BigInt`.
/// Returns `None` for NaN, infinities, and values with a fractional part.
fn whole_f64_to_bigint(f: f64) -> Option<BigInt> {
    if f.is_finite() && f.fract() == 0.0 {
        // Exact for every finite whole f64 (no rounding).
        num_traits::FromPrimitive::from_f64(f)
    } else {
        None
    }
}

/// Hash shared by every integer-valued numeric representation, so that
/// values equal under `=` (Long / BigInt / whole Double) hash identically.
fn hash_integer(n: &BigInt) -> u32 {
    match n.to_i64() {
        Some(l) => hash_i64(l),
        None => hash_string(&n.to_string()),
    }
}

fn maps_equal(a: &MapValue, b: &MapValue) -> bool {
    if a.count() != b.count() {
        return false;
    }
    let mut equal = true;
    a.for_each(|k, v| {
        crate::realization::check_work();
        if equal {
            match b.get(k) {
                Some(bv) if &bv == v => {}
                _ => equal = false,
            }
        }
    });
    equal
}

fn sets_equal(a: &SetValue, b: &SetValue) -> bool {
    if a.count() != b.count() {
        return false;
    }
    for k in a.iter() {
        if !b.contains(k) {
            return false;
        }
    }
    true
}

fn seq_equal(a: &Value, b: &Value) -> bool {
    let a_items = value_to_seq_vec(a);
    let b_items = value_to_seq_vec(b);
    a_items.len() == b_items.len() && a_items.iter().zip(b_items.iter()).all(|(x, y)| x == y)
}

fn value_to_seq_vec(v: &Value) -> Vec<Value> {
    // Iteratively unwrap lazy seqs.
    let mut v = v.clone();
    while let Value::LazySeq(ls) = &v {
        crate::realization::check_work();
        v = crate::realization::for_trait(ls.get());
    }
    match &v {
        Value::List(l) => l
            .get()
            .iter()
            .map(|v| {
                crate::realization::check_work();
                v.clone()
            })
            .collect(),
        Value::Vector(v) => v
            .get()
            .iter()
            .map(|v| {
                crate::realization::check_work();
                v.clone()
            })
            .collect(),
        Value::LazySeq(_) => unreachable!("unwrapped above"),
        Value::Cons(_) | Value::ChunkedCons(_) => {
            let mut result = Vec::new();
            let mut tail = v.clone();
            loop {
                crate::realization::check_work();
                match tail {
                    Value::Nil => break,
                    Value::List(l) => {
                        result.extend(l.get().iter().map(|v| {
                            crate::realization::check_work();
                            v.clone()
                        }));
                        break;
                    }
                    Value::Cons(c) => {
                        result.push(c.get().head.clone());
                        tail = c.get().tail.clone();
                    }
                    Value::ChunkedCons(c) => {
                        result.extend_from_slice(c.get().chunk());
                        tail = c.get().rest().clone();
                    }
                    Value::LazySeq(ls) => {
                        tail = crate::realization::for_trait(ls.get());
                    }
                    _ => break,
                }
            }
            result
        }
        _ => vec![],
    }
}

fn hash_locked_array<T>(array: &std::sync::Mutex<Vec<T>>, hash: impl Fn(&T) -> u32) -> u32 {
    let array = array.lock().unwrap();
    let mut result = 0;
    let mut complete = true;
    for value in array.iter() {
        if !crate::realization::try_check_work() {
            complete = false;
            break;
        }
        result = hash_combine_ordered(result, hash(value));
    }
    drop(array);
    if !complete {
        crate::realization::resume_exhausted();
    }
    result
}

// ── Hashing ───────────────────────────────────────────────────────────────────

impl ClojureHash for Value {
    fn clojure_hash(&self) -> u32 {
        crate::realization::check_work();
        // The root cannot repeat through immutable edges. Bypass the memo for
        // it so a scalar or a collection of scalars needs no table allocation.
        HashContext::default().hash_uncached(self)
    }
}

/// Reuse completed structural hashes within one traversal of persistent data.
/// Addresses identify shared nodes. The hash still depends on their contents.
#[derive(Default)]
struct HashContext {
    completed: Option<HashMap<*const (), u32>>,
    unstable_reads: u64,
    #[cfg(test)]
    visits: usize,
}

impl HashContext {
    fn hash(&mut self, value: &Value) -> u32 {
        crate::realization::check_work();
        let address = match value {
            Value::List(p) => std::ptr::from_ref(p.get()).cast(),
            Value::Vector(p) => std::ptr::from_ref(p.get()).cast(),
            Value::Map(MapValue::Array(p)) => std::ptr::from_ref(p.get()).cast(),
            Value::Map(MapValue::Hash(p)) => std::ptr::from_ref(p.get()).cast(),
            Value::Map(MapValue::Sorted(p)) => std::ptr::from_ref(p.get()).cast(),
            Value::Set(SetValue::Hash(p)) => std::ptr::from_ref(p.get()).cast(),
            Value::Set(SetValue::Sorted(p)) => std::ptr::from_ref(p.get()).cast(),
            Value::Queue(p) => std::ptr::from_ref(p.get()).cast(),
            Value::TypeInstance(p) => std::ptr::from_ref(p.get()).cast(),
            Value::WithMeta(inner, _) | Value::Reduced(inner) => Arc::as_ptr(inner).cast(),
            Value::BooleanArray(_)
            | Value::ByteArray(_)
            | Value::ShortArray(_)
            | Value::IntArray(_)
            | Value::CharArray(_)
            | Value::LongArray(_)
            | Value::FloatArray(_)
            | Value::DoubleArray(_) => {
                self.unstable_reads += 1;
                return self.hash_uncached(value);
            }
            Value::ObjectArray(_)
            | Value::TransientMap(_)
            | Value::TransientSet(_)
            | Value::TransientVector(_)
            | Value::LazySeq(_)
            | Value::Cons(_)
            | Value::ChunkedCons(_) => {
                // Discard saved addresses before any user code can run.
                // Snapshots and realized values hash in their own contexts.
                self.unstable_reads += 1;
                self.completed = None;
                return self.hash_uncached(value);
            }
            _ => return self.hash_uncached(value),
        };

        if let Some(&hash) = self.completed.as_ref().and_then(|memo| memo.get(&address)) {
            return hash;
        }
        let reads_before = self.unstable_reads;
        let hash = self.hash_uncached(value);
        // A persistent collection can contain mutable or lazy values at any
        // depth. Revisit those branches on every occurrence, in traversal order.
        if self.unstable_reads == reads_before {
            self.completed
                .get_or_insert_with(HashMap::new)
                .insert(address, hash);
        }
        hash
    }

    fn hash_uncached(&mut self, value: &Value) -> u32 {
        crate::realization::check_stack();
        #[cfg(test)]
        {
            self.visits += 1;
        }
        match value {
            Value::WithMeta(inner, _) | Value::Reduced(inner) => self.hash(inner),
            Value::Nil => 0,
            Value::Bool(b) => {
                if *b { 1231 } else { 1237 } // Java Boolean.hashCode
            }
            Value::Long(n) => hash_i64(*n),
            Value::Double(f) => {
                // Whole-number doubles hash like their Long equivalent; those
                // outside the i64 range hash like the equal BigInt.
                if f.is_finite() && f.fract() == 0.0 {
                    if let Some(n) = f.to_i64() {
                        return hash_i64(n);
                    }
                    if let Some(n) = whole_f64_to_bigint(*f) {
                        return hash_integer(&n);
                    }
                }
                hash_i64(f.to_bits() as i64)
            }
            // Hash like Long if it fits, otherwise by decimal string; whole
            // Doubles use the same scheme so `=` values hash identically.
            Value::BigInt(n) => hash_integer(n.get()),
            Value::Char(c) => *c as u32,
            Value::Str(s) => hash_string(s.get()),
            Value::Pattern(r) => hash_string(r.get().as_str()),
            Value::Matcher(m) => hash_string(m.get().pattern.get().as_str()),
            Value::Keyword(k) => hash_string(&k.get().to_string()),
            Value::Symbol(s) => hash_string(&s.get().to_string()),
            Value::Uuid(u) => hash_u128(u.get().0),
            Value::NativeObject(obj) => {
                let ptr = obj.get() as *const _ as usize;
                hash_i64(ptr as i64)
            }
            Value::Resource(r) => {
                let ptr = Arc::as_ptr(&r.0) as *const () as usize;
                hash_i64(ptr as i64)
            }
            Value::List(l) => {
                let mut h: u32 = 1;
                for v in l.get().iter() {
                    h = hash_combine_ordered(h, self.hash(v));
                }
                h
            }
            Value::Vector(v) => {
                let mut h: u32 = 1;
                for item in v.get().iter() {
                    h = hash_combine_ordered(h, self.hash(item));
                }
                h
            }
            Value::Map(m) => {
                let mut h: u32 = 0;
                m.for_each(|k, v| {
                    h = hash_combine_unordered(h, hash_combine_ordered(self.hash(k), self.hash(v)));
                });
                h
            }
            Value::Set(s) => {
                let mut h: u32 = 0;
                for k in s.iter() {
                    h = hash_combine_unordered(h, self.hash(k));
                }
                h
            }
            Value::TransientMap(m) => m.get().clojure_hash(),
            Value::TransientSet(s) => s.get().clojure_hash(),
            Value::TransientVector(v) => v.get().clojure_hash(),

            // Arrays
            Value::BooleanArray(a) => hash_locked_array(a.get(), |v| if *v { 1231 } else { 1237 }),
            Value::ByteArray(a) => hash_locked_array(a.get(), |v| *v as u32),
            Value::ShortArray(a) => hash_locked_array(a.get(), |v| *v as u32),
            Value::IntArray(a) => hash_locked_array(a.get(), |v| *v as u32),
            Value::CharArray(a) => hash_locked_array(a.get(), |v| *v as u32),
            Value::LongArray(a) => hash_locked_array(a.get(), |v| hash_i64(*v)),
            Value::FloatArray(a) => hash_locked_array(a.get(), |v| {
                if v.fract() == 0.0
                    && v.is_finite()
                    && let Some(n) = ToPrimitive::to_i64(v)
                {
                    hash_i64(n)
                } else {
                    hash_i64(v.to_bits() as i64)
                }
            }),
            Value::DoubleArray(a) => hash_locked_array(a.get(), |v| {
                if v.fract() == 0.0
                    && v.is_finite()
                    && let Some(n) = ToPrimitive::to_i64(v)
                {
                    hash_i64(n)
                } else {
                    hash_i64(v.to_bits() as i64)
                }
            }),
            Value::ObjectArray(a) => {
                let values = a.get().0.lock().unwrap().clone();
                crate::collections::hash_values(values)
            }

            Value::SharedAtom(a) => Arc::as_ptr(a) as u32,
            Value::ByteBlob(b) => {
                let mut h: u32 = 0;
                for byte in b.iter() {
                    crate::realization::check_work();
                    h = hash_combine_ordered(h, hash_i64(*byte as i64));
                }
                h
            }

            // For non-data types, use pointer identity.
            Value::Fn(f) => f.get() as *const _ as u32,
            Value::BoundFn(f) => f.get() as *const _ as u32,
            Value::NativeFunction(f) => f.get() as *const _ as u32,
            Value::Var(v) => v.get() as *const _ as u32,
            Value::Atom(a) => a.get() as *const _ as u32,
            Value::Namespace(n) => n.get() as *const _ as u32,
            Value::Queue(q) => {
                let mut h: u32 = 1;
                for v in q.get().iter() {
                    h = hash_combine_ordered(h, self.hash(v));
                }
                h
            }
            Value::Macro(f) => f.get() as *const _ as u32,
            Value::BigDecimal(d) => hash_bigdecimal(d.get()),
            Value::Ratio(r) => hash_string(&r.get().to_string()),
            Value::LazySeq(ls) => match crate::realization::for_trait(ls.get()) {
                // An empty lazy seq hashes like any other empty sequential
                // collection (`()`, `[]`), not like nil, so equal keys hash equally.
                Value::Nil => 1,
                realized => realized.clojure_hash(),
            },
            Value::Protocol(p) => p.get() as *const _ as u32,
            Value::ProtocolFn(pf) => pf.get() as *const _ as u32,
            Value::MultiFn(mf) => mf.get() as *const _ as u32,
            Value::Cons(_) | Value::ChunkedCons(_) => {
                // Hash like an ordered sequence.
                let mut h: u32 = 1;
                for v in value_to_seq_vec(value) {
                    h = hash_combine_ordered(h, v.clojure_hash());
                }
                h
            }
            // Pointer identity for concurrency primitives.
            Value::Volatile(v) => v.get() as *const _ as u32,
            Value::Delay(d) => d.get() as *const _ as u32,
            Value::Promise(p) => p.get() as *const _ as u32,
            Value::Future(fu) => fu.get() as *const _ as u32,
            Value::Agent(a) => a.get() as *const _ as u32,
            // Record hash: combine type tag hash with fields hash. A reify
            // instance hashes by identity, as it compares.
            Value::TypeInstance(ti) => {
                if let Some(methods) = &ti.get().methods {
                    return methods.identity() as u32;
                }
                let tag_hash = hash_string(&ti.get().type_tag);
                let mut fields_hash: u32 = 0;
                ti.get().fields.for_each(|k, v| {
                    fields_hash = hash_combine_unordered(
                        fields_hash,
                        hash_combine_ordered(self.hash(k), self.hash(v)),
                    );
                });
                hash_combine_ordered(tag_hash, fields_hash)
            }
            Value::Error(e) => e.get().clojure_hash(),
        }
    }
}

// Implement std::hash::Hash by delegating to ClojureHash.
impl std::hash::Hash for Value {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.clojure_hash().hash(state);
    }
}

// ── Display / pr-str ──────────────────────────────────────────────────────────

impl fmt::Display for Value {
    /// Prints in `pr-str` style (readable): strings are quoted, chars use `\` notation.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[cfg(feature = "no-gc")]
        let _reads = cljrs_gc::region::ReadScope::enter();
        pr_str(self, f, true)
    }
}

/// A wrapper for printing a Value non-readably (for `str`, `println`).
pub struct PrintValue<'a>(pub &'a Value);

impl fmt::Display for PrintValue<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[cfg(feature = "no-gc")]
        let _reads = cljrs_gc::region::ReadScope::enter();
        pr_str(self.0, f, false)
    }
}

/// Print a value.  `readably = true` quotes strings and escapes chars.
pub fn pr_str(v: &Value, f: &mut fmt::Formatter<'_>, readably: bool) -> fmt::Result {
    crate::realization::check_stack();
    match v {
        Value::WithMeta(inner, _) => pr_str(inner, f, readably),
        Value::Reduced(inner) => {
            write!(f, "#reduced ")?;
            pr_str(inner, f, readably)
        }
        Value::Nil => write!(f, "nil"),
        Value::Bool(b) => write!(f, "{b}"),
        Value::Long(n) => write!(f, "{n}"),
        Value::Double(d) => {
            if d.is_infinite() {
                if readably {
                    if *d > 0.0 {
                        write!(f, "##Inf")
                    } else {
                        write!(f, "##-Inf")
                    }
                } else if *d > 0.0 {
                    write!(f, "Infinity")
                } else {
                    write!(f, "-Infinity")
                }
            } else if d.is_nan() {
                if readably {
                    write!(f, "##NaN")
                } else {
                    write!(f, "NaN")
                }
            } else if d.fract() == 0.0 && d.abs() < 1e15 {
                write!(f, "{d:.1}")
            } else {
                write!(f, "{d}")
            }
        }
        Value::BigInt(n) => {
            if readably {
                write!(f, "{}N", n.get())
            } else {
                write!(f, "{}", n.get())
            }
        }
        Value::BigDecimal(d) => {
            let dec = d.get();
            let s = format!("{}", dec);
            // bigdecimal Display omits trailing zeros for zero values (e.g. 0.0 → "0").
            // Preserve scale: if the value has fractional digits but displays without a dot, add them.
            if !s.contains('.') && dec.fractional_digit_count() > 0 {
                let zeros = "0".repeat(dec.fractional_digit_count() as usize);
                if readably {
                    write!(f, "{s}.{zeros}M")
                } else {
                    write!(f, "{s}.{zeros}")
                }
            } else if readably {
                write!(f, "{s}M")
            } else {
                write!(f, "{s}")
            }
        }
        Value::Ratio(r) => write!(f, "{}", r.get()),
        Value::Uuid(u) => {
            let uuid = uuid::Uuid::from_u128(u.get().0);
            if readably {
                write!(f, "#uuid \"{}\"", uuid)
            } else {
                write!(f, "{}", uuid)
            }
        }
        Value::Char(c) => {
            if readably {
                match c {
                    '\n' => write!(f, "\\newline"),
                    '\t' => write!(f, "\\tab"),
                    ' ' => write!(f, "\\space"),
                    '\r' => write!(f, "\\return"),
                    c => write!(f, "\\{c}"),
                }
            } else {
                write!(f, "{c}")
            }
        }
        Value::Str(s) => {
            if readably {
                write!(f, "\"")?;
                for c in s.get().chars() {
                    match c {
                        '"' => write!(f, "\\\"")?,
                        '\\' => write!(f, "\\\\")?,
                        '\n' => write!(f, "\\n")?,
                        '\t' => write!(f, "\\t")?,
                        '\r' => write!(f, "\\r")?,
                        c => write!(f, "{c}")?,
                    }
                }
                write!(f, "\"")
            } else {
                write!(f, "{}", s.get())
            }
        }
        Value::Pattern(r) => {
            if readably {
                write!(f, "#\"")?;
                write!(f, "{}", r.get().as_str())?;
                write!(f, "\"")
            } else {
                write!(f, "#<{}>", r.get())
            }
        }
        Value::Matcher(_) => write!(f, "#<Matcher>"),
        Value::Symbol(s) => write!(f, "{}", s.get()),
        Value::Keyword(k) => write!(f, "{}", k.get()),
        Value::List(l) => {
            write!(f, "(")?;
            let mut first = true;
            for item in l.get().iter() {
                if !first {
                    write!(f, " ")?;
                }
                pr_str(item, f, readably)?;
                first = false;
            }
            write!(f, ")")
        }
        Value::Vector(v) => {
            write!(f, "[")?;
            let mut first = true;
            for item in v.get().iter() {
                if !first {
                    write!(f, " ")?;
                }
                pr_str(item, f, readably)?;
                first = false;
            }
            write!(f, "]")
        }
        Value::Map(m) => {
            write!(f, "{{")?;
            let mut first = true;
            m.for_each(|k, v| {
                // Ignore fmt errors inside the closure — limitations of fmt.
                if !first {
                    let _ = write!(f, ", ");
                }
                let _ = pr_str(k, f, readably);
                let _ = write!(f, " ");
                let _ = pr_str(v, f, readably);
                first = false;
            });
            write!(f, "}}")
        }
        Value::Set(s) => {
            write!(f, "#{{")?;
            let mut first = true;
            for item in s.iter() {
                if !first {
                    write!(f, " ")?;
                }
                pr_str(item, f, readably)?;
                first = false;
            }
            write!(f, "}}")
        }
        Value::BooleanArray(_)
        | Value::ByteArray(_)
        | Value::ShortArray(_)
        | Value::IntArray(_)
        | Value::LongArray(_)
        | Value::CharArray(_)
        | Value::FloatArray(_)
        | Value::DoubleArray(_)
        | Value::ObjectArray(_) => write!(f, "#[array]"),
        Value::Queue(q) => {
            // Printed as a list with a type tag.
            write!(f, "#queue (")?;
            let mut first = true;
            for item in q.get().iter() {
                if !first {
                    write!(f, " ")?;
                }
                pr_str(item, f, readably)?;
                first = false;
            }
            write!(f, ")")
        }
        Value::LazySeq(ls) => pr_str(&crate::realization::for_trait(ls.get()), f, readably),
        Value::Cons(_) | Value::ChunkedCons(_) => {
            write!(f, "(")?;
            let mut tail = v.clone();
            let mut sep = "";
            loop {
                match tail {
                    Value::Nil => break,
                    Value::List(l) => {
                        for item in l.get().iter() {
                            write!(f, "{sep}")?;
                            pr_str(item, f, readably)?;
                            sep = " ";
                        }
                        break;
                    }
                    Value::Cons(c) => {
                        write!(f, "{sep}")?;
                        pr_str(&c.get().head, f, readably)?;
                        sep = " ";
                        tail = c.get().tail.clone();
                    }
                    Value::ChunkedCons(c) => {
                        for item in c.get().chunk() {
                            write!(f, "{sep}")?;
                            pr_str(item, f, readably)?;
                            sep = " ";
                        }
                        tail = c.get().rest().clone();
                    }
                    Value::LazySeq(ls) => {
                        tail = crate::realization::for_trait(ls.get());
                    }
                    other => {
                        write!(f, " . ")?;
                        pr_str(&other, f, readably)?;
                        break;
                    }
                }
            }
            write!(f, ")")
        }
        Value::NativeFunction(nf) => write!(f, "#<NativeFn {}>", nf.get().name),
        Value::BoundFn(_) => write!(f, "#<BoundFn>"),
        Value::Fn(fun) => match &fun.get().name {
            Some(n) => write!(f, "#<Fn {n}>"),
            None => write!(f, "#<Fn>"),
        },
        Value::Macro(m) => match &m.get().name {
            Some(n) => write!(f, "#<Macro {n}>"),
            None => write!(f, "#<Macro>"),
        },
        Value::Var(v) => write!(f, "#'{}/{}", v.get().namespace, v.get().name),
        Value::Atom(a) => write!(f, "#<Atom {}>", a.get().deref()),
        Value::SharedAtom(a) => {
            write!(f, "#<SharedAtom {}>", a.deref_val().type_name())
        }
        Value::ByteBlob(b) => write!(f, "#<ByteBlob {} bytes>", b.len()),
        Value::Namespace(n) => write!(f, "#<Namespace {}>", n.get().name),
        Value::Protocol(p) => write!(f, "#<Protocol {}>", p.get().name),
        Value::ProtocolFn(pf) => {
            write!(
                f,
                "#<fn {}/{}>",
                pf.get().protocol.get().name,
                pf.get().method_name
            )
        }
        Value::MultiFn(mf) => write!(f, "#<MultiFn {}>", mf.get().name),
        Value::Volatile(_) => write!(f, "#<Volatile>"),
        Value::Delay(_) => write!(f, "#<Delay>"),
        Value::Promise(_) => write!(f, "#<Promise>"),
        Value::Future(_) => write!(f, "#<Future>"),
        Value::Agent(_) => write!(f, "#<Agent>"),
        Value::TypeInstance(ti) => {
            let ti = ti.get();
            write!(f, "#{}{{", ti.type_tag)?;
            let mut first = true;
            ti.fields.for_each(|k, v| {
                if !first {
                    let _ = write!(f, ", ");
                }
                let _ = pr_str(k, f, readably);
                let _ = write!(f, " ");
                let _ = pr_str(v, f, readably);
                first = false;
            });
            write!(f, "}}")
        }
        Value::NativeObject(obj) => {
            write!(f, "#<{} {:?}>", obj.get().type_tag(), obj.get().inner())
        }
        Value::Resource(r) => {
            if r.is_closed() {
                write!(f, "#<{} (closed)>", r.resource_type())
            } else {
                write!(f, "#<{}>", r.resource_type())
            }
        }
        Value::TransientMap(_) => write!(f, "#<TransientMap>"),
        Value::TransientSet(_) => write!(f, "#<TransientSet>"),
        Value::TransientVector(_) => write!(f, "#<TransientVector>"),
        Value::Error(e) => {
            write!(f, "#error ")?;
            let map = e.get().to_map().map_err(|_| fmt::Error {})?;
            pr_str(&map, f, readably)
        }
    }
}

// ── Keyword-argument rest normalization ──────────────────────────────────────

impl Value {
    /// Compare Clojure object identity across execution tiers.
    pub fn identical(&self, other: &Value) -> bool {
        macro_rules! peq {
            ($a:expr, $b:expr) => {
                GcPtr::identity_eq($a, $b)
            };
        }
        match (self, other) {
            (Value::Nil, Value::Nil) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Long(a), Value::Long(b)) => a == b,
            (Value::Double(a), Value::Double(b)) => a.to_bits() == b.to_bits(),
            (Value::Char(a), Value::Char(b)) => a == b,
            (Value::Uuid(a), Value::Uuid(b)) => GcPtr::identity_eq(a, b),
            (Value::BigInt(a), Value::BigInt(b)) => GcPtr::identity_eq(a, b),
            (Value::BigDecimal(a), Value::BigDecimal(b)) => GcPtr::identity_eq(a, b),
            (Value::Ratio(a), Value::Ratio(b)) => GcPtr::identity_eq(a, b),
            (Value::Str(a), Value::Str(b)) => GcPtr::identity_eq(a, b),
            (Value::Symbol(a), Value::Symbol(b)) => GcPtr::identity_eq(a, b),
            (Value::Keyword(a), Value::Keyword(b)) => a.get() == b.get(),
            (Value::List(a), Value::List(b)) => peq!(a, b),
            (Value::Vector(a), Value::Vector(b)) => peq!(a, b),
            (Value::Map(a), Value::Map(b)) => match (a, b) {
                (MapValue::Array(a), MapValue::Array(b)) => peq!(a, b),
                (MapValue::Hash(a), MapValue::Hash(b)) => peq!(a, b),
                (MapValue::Sorted(a), MapValue::Sorted(b)) => peq!(a, b),
                _ => false,
            },
            (Value::Set(a), Value::Set(b)) => match (a, b) {
                (SetValue::Hash(a), SetValue::Hash(b)) => peq!(a, b),
                (SetValue::Sorted(a), SetValue::Sorted(b)) => peq!(a, b),
                _ => false,
            },
            (Value::Queue(a), Value::Queue(b)) => peq!(a, b),
            (Value::NativeFunction(a), Value::NativeFunction(b)) => peq!(a, b),
            (Value::Fn(a), Value::Fn(b)) => peq!(a, b),
            (Value::Macro(a), Value::Macro(b)) => peq!(a, b),
            (Value::Var(a), Value::Var(b)) => peq!(a, b),
            (Value::Atom(a), Value::Atom(b)) => peq!(a, b),
            (Value::Namespace(a), Value::Namespace(b)) => peq!(a, b),
            (Value::LazySeq(a), Value::LazySeq(b)) => peq!(a, b),
            (Value::Cons(a), Value::Cons(b)) => peq!(a, b),
            (Value::ChunkedCons(a), Value::ChunkedCons(b)) => peq!(a, b),
            (Value::Protocol(a), Value::Protocol(b)) => peq!(a, b),
            (Value::ProtocolFn(a), Value::ProtocolFn(b)) => peq!(a, b),
            (Value::MultiFn(a), Value::MultiFn(b)) => peq!(a, b),
            (Value::Volatile(a), Value::Volatile(b)) => peq!(a, b),
            (Value::Delay(a), Value::Delay(b)) => peq!(a, b),
            (Value::Promise(a), Value::Promise(b)) => peq!(a, b),
            (Value::Future(a), Value::Future(b)) => peq!(a, b),
            (Value::Agent(a), Value::Agent(b)) => peq!(a, b),
            (Value::TypeInstance(a), Value::TypeInstance(b)) => peq!(a, b),
            (Value::NativeObject(a), Value::NativeObject(b)) => peq!(a, b),
            (Value::BoundFn(a), Value::BoundFn(b)) => peq!(a, b),
            (Value::ObjectArray(a), Value::ObjectArray(b)) => peq!(a, b),
            (Value::IntArray(a), Value::IntArray(b)) => peq!(a, b),
            (Value::LongArray(a), Value::LongArray(b)) => peq!(a, b),
            (Value::ShortArray(a), Value::ShortArray(b)) => peq!(a, b),
            (Value::ByteArray(a), Value::ByteArray(b)) => peq!(a, b),
            (Value::FloatArray(a), Value::FloatArray(b)) => peq!(a, b),
            (Value::DoubleArray(a), Value::DoubleArray(b)) => peq!(a, b),
            (Value::BooleanArray(a), Value::BooleanArray(b)) => peq!(a, b),
            (Value::CharArray(a), Value::CharArray(b)) => peq!(a, b),
            (Value::TransientMap(a), Value::TransientMap(b)) => peq!(a, b),
            (Value::TransientSet(a), Value::TransientSet(b)) => peq!(a, b),
            (Value::TransientVector(a), Value::TransientVector(b)) => peq!(a, b),
            (Value::Error(a), Value::Error(b)) => peq!(a, b),
            (Value::Pattern(a), Value::Pattern(b)) => peq!(a, b),
            (Value::Matcher(a), Value::Matcher(b)) => peq!(a, b),
            (Value::SharedAtom(a), Value::SharedAtom(b)) => Arc::ptr_eq(a, b),
            (Value::ByteBlob(a), Value::ByteBlob(b)) => Arc::ptr_eq(a, b),
            (Value::Resource(a), Value::Resource(b)) => Arc::ptr_eq(&a.0, &b.0),
            (Value::Reduced(a), Value::Reduced(b)) => Arc::ptr_eq(a, b),
            (Value::WithMeta(a, am), Value::WithMeta(b, bm)) => {
                Arc::ptr_eq(a, b) && Arc::ptr_eq(am, bm)
            }
            _ => false,
        }
    }

    /// Normalize a variadic rest sequence into the value a *map-shaped* rest
    /// pattern (`[& {:keys [a b]}]`) destructures against.
    ///
    /// This is Clojure's `seq-to-map-for-destructuring`, and every execution
    /// tier must agree on it — the tree-walker calls it from `bind_fn_params`,
    /// the IR interpreter and the compiled tiers reach it through
    /// `KnownFn::KwargsMap` / `rt_kwargs_map`.  A divergence here is issue
    /// #368.
    ///
    /// - Zero or one argument: the lone value *is* the map, returned verbatim.
    ///   `(f {:a 1})` therefore keeps the caller's map identity — a sorted map
    ///   stays sorted, metadata stays attached — and `(f)` / `(f nil)` bind
    ///   `nil`, which reads like an empty map for every `:keys` lookup.
    /// - Otherwise the arguments are alternating key/value pairs, optionally
    ///   followed by a trailing map whose entries win over the pairs before it
    ///   (Clojure 1.11's keyword-argument calling convention).
    ///
    /// An odd argument count with no trailing map is a caller error, reported
    /// the way Clojure reports it rather than dropping the dangling key.
    pub fn from_kwargs_rest(mut entries: Vec<Value>) -> Result<Value, ValueError> {
        if entries.len() < 2 {
            return Ok(entries.pop().unwrap_or(Value::Nil));
        }

        // A trailing map is only a trailing map when what precedes it pairs up
        // evenly; `(f :a {:x 1})` passes a map as `:a`'s *value*.  Match through
        // any `WithMeta` wrapper — a map carrying metadata is still a map.
        let trailing = match entries.last().map(Value::unwrap_meta) {
            Some(Value::Map(_)) if !entries.len().is_multiple_of(2) => entries.pop(),
            _ => None,
        };

        if !entries.len().is_multiple_of(2) {
            let key = entries.last().expect("odd length implies a last entry");
            return Err(ValueError::Other(format!(
                "No value supplied for key: {}",
                PrintValue(key)
            )));
        }

        let mut result = MapValue::from_flat_entries(entries);
        if let Some(Value::Map(map)) = trailing.as_ref().map(Value::unwrap_meta) {
            for (key, value) in map.iter() {
                result = result.assoc(key.clone(), value.clone());
            }
        }
        Ok(Value::Map(result))
    }
}

// ── Metadata helpers ─────────────────────────────────────────────────────────

impl Value {
    /// Strip any `WithMeta` wrapper, returning the underlying value.
    pub fn unwrap_meta(&self) -> &Value {
        match self {
            Value::WithMeta(inner, _) => inner.unwrap_meta(),
            other => other,
        }
    }

    /// Return metadata if present, or `None`.
    pub fn get_meta(&self) -> Option<&Value> {
        match self {
            Value::WithMeta(_, meta) => Some(meta),
            _ => None,
        }
    }

    /// Return a new value with metadata attached.
    pub fn with_meta(self, meta: Value) -> Value {
        match self {
            Value::WithMeta(inner, _) => Value::WithMeta(inner, Arc::new(meta)),
            other => Value::WithMeta(Arc::new(other), Arc::new(meta)),
        }
    }
}

// ── type_name helper ──────────────────────────────────────────────────────────

impl Value {
    /// A human-readable type name for error messages.
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::WithMeta(inner, _) => inner.type_name(),
            Value::Reduced(_) => "reduced",
            Value::Nil => "nil",
            Value::Bool(_) => "boolean",
            Value::Long(_) => "long",
            Value::Double(_) => "double",
            Value::BigInt(_) => "bigint",
            Value::BigDecimal(_) => "bigdecimal",
            Value::Ratio(_) => "ratio",
            Value::Char(_) => "char",
            Value::Str(_) => "string",
            Value::Pattern(_) => "pattern",
            Value::Matcher(_) => "matcher",
            Value::Symbol(_) => "symbol",
            Value::Keyword(_) => "keyword",
            Value::Uuid(_) => "uuid",
            Value::List(_) => "list",
            Value::Vector(_) => "vector",
            Value::Map(_) => "map",
            Value::Set(_) => "set",
            Value::Queue(_) => "queue",
            Value::NativeFunction(_)
            | Value::Fn(_)
            | Value::BoundFn(_)
            | Value::Macro(_)
            | Value::ProtocolFn(_)
            | Value::MultiFn(_) => "fn",
            Value::Var(_) => "var",
            Value::Atom(_) => "atom",
            Value::SharedAtom(_) => "shared-atom",
            Value::ByteBlob(_) => "byte-blob",
            Value::Namespace(_) => "namespace",
            Value::LazySeq(_) => "lazyseq",
            Value::Cons(_) | Value::ChunkedCons(_) => "cons",
            Value::Protocol(_) => "protocol",
            Value::Volatile(_) => "volatile",
            Value::Delay(_) => "delay",
            Value::Promise(_) => "promise",
            Value::Future(_) => "future",
            Value::Agent(_) => "agent",
            Value::TypeInstance(_) => "record",
            Value::NativeObject(_) => "native-object",
            Value::BooleanArray(_) => "boolean-array",
            Value::ByteArray(_) => "byte-array",
            Value::ShortArray(_) => "short-array",
            Value::IntArray(_) => "int-array",
            Value::LongArray(_) => "long-array",
            Value::FloatArray(_) => "float-array",
            Value::DoubleArray(_) => "double-array",
            Value::CharArray(_) => "char-array",
            Value::ObjectArray(_) => "object-array",
            Value::Resource(r) => r.resource_type(),
            Value::TransientMap(_) => "transient-map",
            Value::TransientSet(_) => "transient-set",
            Value::TransientVector(_) => "transient-vector",
            Value::Error(_) => "error",
        }
    }

    /// Convenience: wrap a `&str` in `Value::Str`.
    pub fn string(s: impl Into<String>) -> Self {
        Value::Str(GcPtr::new(s.into()))
    }

    /// Construct a UUID value with distinct object identity.
    pub fn uuid(value: u128) -> Self {
        Value::Uuid(GcPtr::new(UuidValue(value)))
    }

    /// Convenience: build a `[key val]` map entry (a tagged 2-element vector).
    pub fn map_entry(key: Value, val: Value) -> Self {
        Value::Vector(GcPtr::new(PersistentVector::map_entry(key, val)))
    }

    /// True only for map entries (`[k v]` pairs from seq'ing a map, `find`,
    /// or the `map-entry` constructor) — not for plain 2-element vectors.
    pub fn is_map_entry(&self) -> bool {
        matches!(self.unwrap_meta(), Value::Vector(v) if v.get().is_map_entry())
    }

    /// Convenience: wrap a `Symbol`.
    pub fn symbol(s: Symbol) -> Self {
        Value::Symbol(GcPtr::new(s))
    }

    /// Convenience: wrap a `Keyword`.
    pub fn keyword(k: Keyword) -> Self {
        Value::Keyword(GcPtr::new(k))
    }

    /// True for sequential collections (list, vector, lazy seq, cons).
    pub fn is_sequential(&self) -> bool {
        matches!(
            self,
            Value::List(_)
                | Value::Vector(_)
                | Value::LazySeq(_)
                | Value::Cons(_)
                | Value::ChunkedCons(_)
        )
    }

    /// True for any collection.
    pub fn is_coll(&self) -> bool {
        self.unwrap_meta().is_coll_inner()
    }

    fn is_coll_inner(&self) -> bool {
        match self {
            Value::List(_)
            | Value::Vector(_)
            | Value::Map(_)
            | Value::Set(_)
            | Value::Queue(_)
            | Value::LazySeq(_)
            | Value::Cons(_)
            | Value::ChunkedCons(_) => true,
            Value::TypeInstance(ti) => ti.get().is_record(),
            _ => false,
        }
    }

    /// The entries of a map or a record, with or without metadata. `None` for
    /// every other value.
    ///
    /// `map?` is true for exactly the values that have this view.
    pub fn as_map(&self) -> Option<&MapValue> {
        match self.unwrap_meta() {
            Value::Map(m) => Some(m),
            Value::TypeInstance(ti) if ti.get().is_record() => Some(&ti.get().fields),
            _ => None,
        }
    }
}

impl cljrs_gc::Trace for Value {
    #[cfg(feature = "no-gc")]
    fn immutable_children(&self) -> bool {
        true
    }
    fn trace(&self, visitor: &mut cljrs_gc::MarkVisitor) {
        use cljrs_gc::GcVisitor as _;
        match self {
            Value::Reduced(inner) => inner.trace(visitor),
            Value::WithMeta(inner, meta) => {
                inner.trace(visitor);
                meta.trace(visitor);
            }
            Value::Nil | Value::Bool(_) | Value::Long(_) | Value::Double(_) | Value::Char(_) => {}
            Value::Uuid(p) => visitor.visit(p),
            Value::BigInt(p) => visitor.visit(p),
            Value::BigDecimal(p) => visitor.visit(p),
            Value::Ratio(p) => visitor.visit(p),
            Value::Str(p) => visitor.visit(p),
            Value::Pattern(p) => visitor.visit(p),
            Value::Matcher(m) => visitor.visit(m),
            Value::Symbol(p) => visitor.visit(p),
            Value::Keyword(p) => visitor.visit(p),
            Value::List(p) => visitor.visit(p),
            Value::Vector(p) => visitor.visit(p),
            Value::Map(m) => m.trace(visitor),
            Value::Set(s) => s.trace(visitor),
            Value::Queue(p) => visitor.visit(p),
            Value::NativeFunction(p) => visitor.visit(p),
            Value::BoundFn(p) => visitor.visit(p),
            Value::Fn(p) | Value::Macro(p) => visitor.visit(p),
            Value::Var(p) => visitor.visit(p),
            Value::Atom(p) => visitor.visit(p),
            Value::Namespace(p) => visitor.visit(p),
            Value::LazySeq(p) => visitor.visit(p),
            Value::Cons(p) => visitor.visit(p),
            Value::ChunkedCons(p) => visitor.visit(p),
            Value::Protocol(p) => visitor.visit(p),
            Value::ProtocolFn(p) => visitor.visit(p),
            Value::MultiFn(p) => visitor.visit(p),
            Value::Volatile(p) => visitor.visit(p),
            Value::Delay(p) => visitor.visit(p),
            Value::Promise(p) => visitor.visit(p),
            Value::Future(p) => visitor.visit(p),
            Value::Agent(p) => visitor.visit(p),
            Value::TypeInstance(p) => visitor.visit(p),
            Value::ObjectArray(p) => visitor.visit(p),
            // Primitive arrays have no child Values, but their boxes live on
            // the GC heap and must themselves be marked.
            Value::BooleanArray(p) => visitor.visit(p),
            Value::ByteArray(p) => visitor.visit(p),
            Value::ShortArray(p) => visitor.visit(p),
            Value::IntArray(p) => visitor.visit(p),
            Value::LongArray(p) => visitor.visit(p),
            Value::FloatArray(p) => visitor.visit(p),
            Value::DoubleArray(p) => visitor.visit(p),
            Value::CharArray(p) => visitor.visit(p),
            Value::NativeObject(p) => visitor.visit(p),
            // Resource, SharedAtom, and ByteBlob are Arc-ref-counted outside the
            // GC heap — nothing to trace through the GC visitor.
            Value::Resource(_) | Value::SharedAtom(_) | Value::ByteBlob(_) => {}
            Value::TransientMap(m) => visitor.visit(m),
            Value::TransientVector(p) => visitor.visit(p),
            Value::TransientSet(m) => visitor.visit(m),
            Value::Error(e) => visitor.visit(e),
        }
    }
}

impl cljrs_gc::Trace for MapValue {
    fn trace(&self, visitor: &mut cljrs_gc::MarkVisitor) {
        use cljrs_gc::GcVisitor as _;
        match self {
            MapValue::Array(p) => visitor.visit(p),
            MapValue::Hash(p) => visitor.visit(p),
            MapValue::Sorted(p) => visitor.visit(p),
        }
    }
}

// ── TypeInstance ──────────────────────────────────────────────────────────────

/// The form that made a [`TypeInstance`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatatypeKind {
    /// `defrecord`: a map with named fields.
    Record,
    /// `deftype`: a bare type, possibly with mutable fields.
    Type,
    /// `reify`: an anonymous instance of some protocols.
    Reify,
}

/// A `defrecord`, `deftype` or `reify` instance.  `type_tag` identifies the
/// concrete type; `fields` holds the key/value pairs (keyword → value).
#[derive(Clone, Debug)]
pub struct TypeInstance {
    pub type_tag: Arc<str>,
    /// Only a `Record` is a map to Clojure code. The other two keep their
    /// fields in the same place, but `map?` and `keys` do not see them.
    pub kind: DatatypeKind,
    pub fields: MapValue,
    /// Mutable `deftype` fields (`^:unsynchronized-mutable` /
    /// `^:volatile-mutable`), held in an interior-mutable cell — an `Atom` over
    /// a keyword→value map — so `set!` can update them in place. `None` for
    /// `defrecord`, `reify`, and immutable `deftype`s. Instances are `!Send`,
    /// so one shared cell needs no stronger volatility than an `Atom`.
    pub mutable: Option<GcPtr<crate::types::Atom>>,
    /// The methods of a `reify` instance. Protocol dispatch prefers them to the
    /// impls registered under `type_tag`. `None` for `defrecord` and `deftype`
    /// instances.
    pub methods: Option<crate::InstanceMethods>,
}

impl TypeInstance {
    /// True for a `defrecord` instance.
    pub fn is_record(&self) -> bool {
        self.kind == DatatypeKind::Record
    }

    /// An instance of the same type with other fields.
    ///
    /// A `reify` instance is an error, as in Clojure. It has no fields, and it
    /// compares by its method table, which the result would share.
    pub fn with_fields(&self, fields: MapValue) -> crate::ValueResult<Self> {
        if self.kind == DatatypeKind::Reify {
            return Err(crate::ValueError::WrongType {
                expected: "map or vector",
                got: "reify instance".to_string(),
            });
        }
        Ok(Self {
            fields,
            ..self.clone()
        })
    }
}

impl cljrs_gc::Trace for TypeInstance {
    fn trace(&self, visitor: &mut cljrs_gc::MarkVisitor) {
        use cljrs_gc::GcVisitor as _;
        self.fields.trace(visitor);
        if let Some(m) = &self.mutable {
            visitor.visit(m);
        }
        if let Some(methods) = &self.methods {
            methods.trace(visitor);
        }
    }
}

#[allow(clippy::items_after_test_module)]
#[cfg(test)]
mod tests {
    use super::*;

    fn kw(s: &str) -> Value {
        Value::keyword(Keyword::simple(s))
    }
    #[allow(dead_code)]
    fn sym(s: &str) -> Value {
        Value::symbol(Symbol::simple(s))
    }
    fn int(n: i64) -> Value {
        Value::Long(n)
    }
    fn s(v: &str) -> Value {
        Value::string(v)
    }

    fn vector<const N: usize>(items: [Value; N]) -> Value {
        Value::Vector(GcPtr::new(PersistentVector::from_iter(items)))
    }

    #[test]
    fn shared_vector_hash_visits_distinct_nodes() {
        let depth = 22;
        let mut shared = vector([int(7)]);
        let mut expected = hash_combine_ordered(1, hash_i64(7));
        for _ in 0..depth {
            shared = vector([shared.clone(), shared]);
            expected = hash_combine_ordered(hash_combine_ordered(1, expected), expected);
        }

        // Both the first and repeated traversal must do work proportional to
        // the allocated graph, even without any state from an earlier hash.
        for _ in 0..2 {
            let mut context = HashContext::default();
            assert_eq!(context.hash_uncached(&shared), expected);
            assert_eq!(context.visits, depth + 2); // vectors plus the scalar
        }
    }

    #[test]
    fn overlapping_predecessor_hashes_are_reused() {
        let nodes = 31;
        let (mut a, mut b) = (vector([int(0)]), vector([int(1)]));
        let (mut a_hash, mut b_hash) = (
            hash_combine_ordered(1, hash_i64(0)),
            hash_combine_ordered(1, hash_i64(1)),
        );
        for _ in 2..nodes {
            (a, b) = (b.clone(), vector([b, a]));
            (a_hash, b_hash) = (
                b_hash,
                hash_combine_ordered(hash_combine_ordered(1, b_hash), a_hash),
            );
        }

        let mut context = HashContext::default();
        assert_eq!(context.hash_uncached(&b), b_hash);
        assert_eq!(context.visits, nodes + 2); // vectors plus the two scalars
    }

    #[test]
    fn flat_and_unary_hash_controls() {
        let mut context = HashContext::default();
        let mut value = vector([int(1), int(2), int(3)]);
        let mut expected = (1..=3).fold(1, |hash, n| hash_combine_ordered(hash, hash_i64(n)));
        assert_eq!(context.hash_uncached(&value), expected);
        assert!(context.completed.is_none());

        let depth = 22;
        for _ in 0..depth {
            value = vector([value]);
            expected = hash_combine_ordered(1, expected);
        }
        let mut context = HashContext::default();
        assert_eq!(context.hash_uncached(&value), expected);
        assert_eq!(context.visits, depth + 4); // vectors plus the three scalars
    }

    #[test]
    fn mutable_arrays_keep_enclosing_collections_out_of_the_memo() {
        let array = GcPtr::new(Mutex::new(vec![1]));
        let child = vector([Value::IntArray(array.clone())]);
        let parent = vector([child]);
        let mut context = HashContext::default();

        assert_eq!(context.hash(&parent), parent.clojure_hash());
        assert!(context.completed.is_none());

        array.get().lock().unwrap()[0] = 2;
        let expected = hash_combine_ordered(1, hash_combine_ordered(1, hash_combine_ordered(0, 2)));
        assert_eq!(context.hash(&parent), expected);
    }

    #[test]
    fn bigdecimal_hash_ignores_scale() {
        use std::str::FromStr;
        let dec =
            |t: &str| Value::BigDecimal(GcPtr::new(bigdecimal::BigDecimal::from_str(t).unwrap()));
        for group in [
            &["1", "1.0", "1.000", "10E-1", "0.1E1"][..],
            &["0", "0.0", "0.000", "-0.0", "0E3"][..],
            &["100", "1E2", "100.00", "10E1"][..],
            &["-1.5", "-1.50", "-15E-1"][..],
            &["0.001", "1E-3", "0.00100"][..],
        ] {
            let h = dec(group[0]).clojure_hash();
            for t in group {
                assert_eq!(dec(group[0]), dec(t), "{t} should equal {}", group[0]);
                assert_eq!(dec(t).clojure_hash(), h, "{t} vs {}", group[0]);
            }
        }
        // Numerically distinct values keep distinct hashes.
        assert_ne!(dec("1").clojure_hash(), dec("10").clojure_hash());
        assert_ne!(dec("1").clojure_hash(), dec("0.1").clojure_hash());
        assert_ne!(dec("1").clojure_hash(), dec("-1").clojure_hash());
    }

    // ── Equality ──────────────────────────────────────────────────────────────

    #[test]
    fn test_nil_eq() {
        assert_eq!(Value::Nil, Value::Nil);
        assert_ne!(Value::Nil, int(0));
    }

    fn empty_lazy_seq() -> Value {
        #[derive(Debug)]
        struct NilThunk;
        impl cljrs_gc::Trace for NilThunk {
            fn trace(&self, _: &mut cljrs_gc::MarkVisitor) {}
        }
        impl crate::types::Thunk for NilThunk {
            fn force(&self) -> crate::ValueResult<Value> {
                Ok(Value::Nil)
            }
        }
        Value::LazySeq(GcPtr::new(LazySeq::new(Box::new(NilThunk))))
    }

    /// Regression test for issue #513: an empty lazy seq is an empty
    /// sequential collection, not nil, and hashes like `[]` / `()`.
    #[test]
    fn test_empty_lazy_seq_eq_and_hash() {
        let e = empty_lazy_seq();
        let empty_vec = Value::Vector(GcPtr::new(PersistentVector::empty()));
        let empty_list = Value::List(GcPtr::new(PersistentList::empty()));

        // Not equal to nil, in either order.
        assert_ne!(e, Value::Nil);
        assert_ne!(Value::Nil, e);
        // Equal to empty sequential collections, in either order.
        assert_eq!(e, empty_vec);
        assert_eq!(empty_vec, e);
        assert_eq!(e, empty_list);
        assert_eq!(empty_list, e);
        // Equal to another empty lazy seq, including a nested one.
        assert_eq!(e, empty_lazy_seq());
        // Not equal to non-empty sequential collections.
        let one = Value::Vector(GcPtr::new(PersistentVector::from_iter([int(1)])));
        assert_ne!(e, one);
        assert_ne!(one, e);

        // Hash agrees with the empty sequential hash, not nil's.
        assert_eq!(e.clojure_hash(), empty_vec.clojure_hash());
        assert_eq!(e.clojure_hash(), empty_list.clojure_hash());
        assert_ne!(e.clojure_hash(), Value::Nil.clojure_hash());
    }

    #[test]
    fn test_numeric_cross_type() {
        let big1 = Value::BigInt(GcPtr::new(BigInt::from(1i64)));
        assert_eq!(int(1), big1.clone());
        assert_eq!(big1, int(1));
        // 1.0 == 1
        assert_eq!(Value::Double(1.0), int(1));
        assert_eq!(int(1), Value::Double(1.0));
        // 1.5 != 1
        assert_ne!(Value::Double(1.5), int(1));
    }

    // ── Numeric equivalence: transitivity + hash coherence (issue #511) ──────

    fn big(n: BigInt) -> Value {
        Value::BigInt(GcPtr::new(n))
    }

    /// Every integer-valued representation of `n` that can represent it exactly.
    fn reprs(n: &BigInt) -> Vec<Value> {
        let mut out = vec![big(n.clone())];
        if let Some(l) = n.to_i64() {
            out.push(int(l));
        }
        if let Some(f) = n.to_f64()
            && whole_f64_to_bigint(f).as_ref() == Some(n)
        {
            out.push(Value::Double(f));
        }
        out
    }

    fn numeric_samples() -> Vec<Value> {
        let two53 = BigInt::from(1i64 << 53);
        let two63 = BigInt::from(i64::MAX) + 1i32;
        let mut ints: Vec<BigInt> = vec![
            BigInt::from(0),
            BigInt::from(1),
            BigInt::from(-1),
            BigInt::from(42),
            two53.clone() - 1i32,
            two53.clone(),
            two53.clone() + 1i32, // not exactly representable as f64
            -two53.clone(),
            -(two53.clone() + 1i32),
            BigInt::from(i64::MAX),
            BigInt::from(i64::MIN),
            two63.clone(),
            -two63.clone() - 1i32,
            BigInt::from(1u128 << 70),
            BigInt::from(1u128 << 70) + 1i32,
            -BigInt::from(1u128 << 70),
        ];
        ints.dedup();
        let mut vals: Vec<Value> = ints.iter().flat_map(reprs).collect();
        // Values that round to a neighbouring integer when converted to f64.
        vals.push(Value::Double((1i64 << 53) as f64));
        vals.push(Value::Double(i64::MAX as f64));
        vals.push(Value::Double(1.5));
        vals.push(Value::Double(-0.0));
        vals
    }

    #[test]
    fn test_numeric_bigint_double_eq() {
        let one_n = big(BigInt::from(1));
        assert_eq!(Value::Double(1.0), one_n);
        assert_eq!(one_n, Value::Double(1.0));
        assert_ne!(Value::Double(1.5), one_n);
        // 2^53 + 1 is not representable as a double; must not compare equal
        // to the nearest double (2^53).
        let p = big(BigInt::from((1i64 << 53) + 1));
        assert_ne!(p, Value::Double((1i64 << 53) as f64));
        // Large whole doubles beyond i64 compare exactly with BigInt.
        let huge = BigInt::from(1u128 << 70);
        assert_eq!(big(huge.clone()), Value::Double((1u128 << 70) as f64));
        assert_ne!(big(huge + 1i32), Value::Double((1u128 << 70) as f64));
        assert_ne!(Value::Double(f64::NAN), one_n);
        assert_ne!(Value::Double(f64::INFINITY), one_n);
    }

    #[test]
    fn test_numeric_eq_transitive_and_hash_coherent() {
        let vals = numeric_samples();
        for a in &vals {
            for b in &vals {
                if a == b {
                    assert_eq!(b, a, "symmetry: {a:?} {b:?}");
                    assert_eq!(
                        a.clojure_hash(),
                        b.clojure_hash(),
                        "equal values must hash equally: {a:?} {b:?}"
                    );
                    for c in &vals {
                        if b == c {
                            assert_eq!(a, c, "transitivity: {a:?} = {b:?} = {c:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_hash_set_cardinality_independent_of_order() {
        use crate::collections::PersistentHashSet;
        let groups: Vec<Vec<Value>> = vec![
            vec![int(1), Value::Double(1.0), big(BigInt::from(1))],
            vec![int(-7), Value::Double(-7.0), big(BigInt::from(-7))],
            vec![
                int(1i64 << 53),
                Value::Double((1i64 << 53) as f64),
                big(BigInt::from(1i64 << 53)),
                big(BigInt::from((1i64 << 53) + 1)),
            ],
            vec![
                Value::Double((1u128 << 70) as f64),
                big(BigInt::from(1u128 << 70)),
                big(BigInt::from(1u128 << 70) + 1i32),
            ],
        ];
        for g in groups {
            let n = g.len();
            let mut counts = Vec::new();
            // All rotations and their reversals.
            for r in 0..n {
                for rev in [false, true] {
                    let mut perm: Vec<Value> = g[r..].iter().chain(&g[..r]).cloned().collect();
                    if rev {
                        perm.reverse();
                    }
                    let mut set = PersistentHashSet::empty();
                    for v in &perm {
                        set = set.conj(v.clone());
                    }
                    for v in &g {
                        assert!(set.contains(v), "membership of {v:?} in {perm:?}");
                    }
                    counts.push(set.count());
                }
            }
            assert!(counts.windows(2).all(|w| w[0] == w[1]), "{g:?}: {counts:?}");
        }
    }

    #[test]
    fn test_nan_not_equal_to_itself() {
        let nan = Value::Double(f64::NAN);
        assert_ne!(nan, nan.clone());
    }

    #[test]
    fn test_string_equality() {
        assert_eq!(s("hello"), s("hello"));
        assert_ne!(s("hello"), s("world"));
    }

    #[test]
    fn test_list_vector_seq_equality() {
        let list = Value::List(GcPtr::new(PersistentList::from_iter([int(1), int(2)])));
        let vec = Value::Vector(GcPtr::new(PersistentVector::from_iter([int(1), int(2)])));
        // Clojure: (= '(1 2) [1 2]) => true
        assert_eq!(list, vec);
    }

    #[test]
    fn test_map_equality_order_independent() {
        let mut a = MapValue::empty();
        a = a.assoc(kw("a"), int(1));
        a = a.assoc(kw("b"), int(2));

        let mut b = MapValue::empty();
        b = b.assoc(kw("b"), int(2));
        b = b.assoc(kw("a"), int(1));

        assert_eq!(Value::Map(a), Value::Map(b));
    }

    // ── Hashing ───────────────────────────────────────────────────────────────

    #[test]
    fn test_hash_consistency() {
        let big1 = Value::BigInt(GcPtr::new(BigInt::from(1i64)));
        assert_eq!(int(1).clojure_hash(), big1.clojure_hash());
    }

    #[test]
    fn test_hash_whole_double() {
        // (= 1 1.0) → true, so (hash 1) == (hash 1.0)
        assert_eq!(int(1).clojure_hash(), Value::Double(1.0).clojure_hash());
    }

    // ── Display ───────────────────────────────────────────────────────────────

    #[test]
    fn test_pr_str_nil() {
        assert_eq!(Value::Nil.to_string(), "nil");
    }

    #[test]
    fn test_pr_str_string() {
        assert_eq!(s("hello").to_string(), "\"hello\"");
        assert_eq!(s("a\"b").to_string(), "\"a\\\"b\"");
    }

    #[test]
    fn test_pr_str_char() {
        assert_eq!(Value::Char('a').to_string(), "\\a");
        assert_eq!(Value::Char('\n').to_string(), "\\newline");
    }

    #[test]
    fn test_pr_str_list() {
        let l = Value::List(GcPtr::new(PersistentList::from_iter([int(1), int(2)])));
        assert_eq!(l.to_string(), "(1 2)");
    }

    #[test]
    fn test_pr_str_vector() {
        let v = Value::Vector(GcPtr::new(PersistentVector::from_iter([int(1), int(2)])));
        assert_eq!(v.to_string(), "[1 2]");
    }

    #[test]
    #[allow(clippy::approx_constant)]
    fn test_pr_str_double() {
        assert_eq!(Value::Double(1.0).to_string(), "1.0");
        assert_eq!(Value::Double(3.14).to_string(), "3.14");
        assert_eq!(Value::Double(f64::INFINITY).to_string(), "##Inf");
        assert_eq!(Value::Double(f64::NEG_INFINITY).to_string(), "##-Inf");
        assert_eq!(Value::Double(f64::NAN).to_string(), "##NaN");
    }

    // ── Keyword-argument rest normalization ──────────────────────────────────

    fn kwargs(entries: Vec<Value>) -> Value {
        Value::from_kwargs_rest(entries).expect("well-formed kwargs")
    }

    fn map_of(entries: Vec<Value>) -> Value {
        Value::Map(MapValue::from_flat_entries(entries))
    }

    #[test]
    fn kwargs_rest_empty_and_lone_values_pass_through() {
        // `(f)` and `(f nil)` both bind nil, as in Clojure — `:as` sees the
        // rest value itself, so an empty map here would be observable.
        assert_eq!(kwargs(vec![]), Value::Nil);
        assert_eq!(kwargs(vec![Value::Nil]), Value::Nil);
        // A lone argument is the map verbatim, whatever it is: no rebuild, so
        // map identity (and with it sortedness and metadata) survives, and a
        // non-map is handed on for `get` to return nil against.
        assert_eq!(kwargs(vec![kw("a")]), kw("a"));
        let sorted = Value::Map(MapValue::Sorted(GcPtr::new(SortedMap::from_pairs(vec![
            (kw("b"), int(1)),
            (kw("a"), int(2)),
        ]))));
        assert!(matches!(
            kwargs(vec![sorted.clone()]),
            Value::Map(MapValue::Sorted(_))
        ));
        let with_meta = map_of(vec![kw("a"), int(1)]).with_meta(map_of(vec![kw("t"), int(1)]));
        assert_eq!(kwargs(vec![with_meta.clone()]), with_meta);
    }

    #[test]
    fn kwargs_rest_pairs_build_a_map() {
        assert_eq!(
            kwargs(vec![kw("a"), int(1), kw("b"), int(2)]),
            map_of(vec![kw("a"), int(1), kw("b"), int(2)])
        );
        // Duplicate keys: last wins, as for a map literal built by assoc.
        assert_eq!(
            kwargs(vec![kw("a"), int(1), kw("a"), int(2)]),
            map_of(vec![kw("a"), int(2)])
        );
    }

    #[test]
    fn kwargs_rest_trailing_map_merges_and_wins() {
        // `(f :a 1 {:b 2})` — the trailing map's entries join the pairs...
        assert_eq!(
            kwargs(vec![kw("a"), int(1), map_of(vec![kw("b"), int(2)])]),
            map_of(vec![kw("a"), int(1), kw("b"), int(2)])
        );
        // ...and beat them on a clash.
        assert_eq!(
            kwargs(vec![kw("a"), int(1), map_of(vec![kw("a"), int(9)])]),
            map_of(vec![kw("a"), int(9)])
        );
        // A map carrying metadata is still a trailing map: `with_meta` wraps
        // rather than annotates, so matching the raw `Value` would miss it.
        let meta_map = map_of(vec![kw("b"), int(2)]).with_meta(map_of(vec![kw("t"), int(1)]));
        assert_eq!(
            kwargs(vec![kw("a"), int(1), meta_map]),
            map_of(vec![kw("a"), int(1), kw("b"), int(2)])
        );
    }

    #[test]
    fn kwargs_rest_map_in_value_position_is_not_a_trailing_map() {
        // Even arity: the map is `:a`'s value, not a trailing map to merge.
        let inner = map_of(vec![kw("x"), int(1)]);
        assert_eq!(
            kwargs(vec![kw("a"), inner.clone()]),
            map_of(vec![kw("a"), inner])
        );
    }

    #[test]
    fn kwargs_rest_dangling_key_is_an_error() {
        // Clojure's message, and an error rather than the silently dropped
        // argument a bare `chunks(2)` would produce.
        let err = Value::from_kwargs_rest(vec![kw("a"), int(1), kw("b")])
            .expect_err("odd arity with no trailing map");
        assert_eq!(err.to_string(), "No value supplied for key: :b");
    }
}

// Ord impl for Value

impl PartialOrd for Value {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Value {
    fn cmp(&self, other: &Self) -> Ordering {
        crate::realization::check_work();
        crate::realization::check_stack();
        // Strip metadata for comparison.
        let a = self.unwrap_meta();
        let b = other.unwrap_meta();
        if !std::ptr::eq(a, self) || !std::ptr::eq(b, other) {
            return a.cmp(b);
        }
        // Same-type fast paths first, then cross-type numeric, then type-discriminant fallback.
        match (self, other) {
            // ── Nil ──
            (Value::Nil, Value::Nil) => Ordering::Equal,

            // ── Booleans ──
            (Value::Bool(a), Value::Bool(b)) => a.cmp(b),

            // ── Numerics (same type) ──
            (Value::Long(a), Value::Long(b)) => a.cmp(b),
            (Value::Double(a), Value::Double(b)) => total_cmp_f64(*a, *b),
            (Value::BigInt(a), Value::BigInt(b)) => a.get().cmp(b.get()),
            (Value::BigDecimal(a), Value::BigDecimal(b)) => {
                // BigDecimal doesn't impl Ord; compare via PartialOrd then string fallback.
                a.get()
                    .partial_cmp(b.get())
                    .unwrap_or_else(|| a.get().to_string().cmp(&b.get().to_string()))
            }
            (Value::Ratio(a), Value::Ratio(b)) => a.get().cmp(b.get()),

            // ── Cross-type numerics (promote to common type) ──
            (Value::Long(a), Value::Double(b)) => total_cmp_f64(*a as f64, *b),
            (Value::Double(a), Value::Long(b)) => total_cmp_f64(*a, *b as f64),
            (Value::Long(a), Value::BigInt(b)) => BigInt::from(*a).cmp(b.get()),
            (Value::BigInt(a), Value::Long(b)) => a.get().cmp(&BigInt::from(*b)),
            (Value::Long(a), Value::Ratio(b)) => {
                num_rational::Ratio::from(BigInt::from(*a)).cmp(b.get())
            }
            (Value::Ratio(a), Value::Long(b)) => {
                a.get().cmp(&num_rational::Ratio::from(BigInt::from(*b)))
            }
            (Value::BigInt(a), Value::Ratio(b)) => {
                num_rational::Ratio::from(a.get().clone()).cmp(b.get())
            }
            (Value::Ratio(a), Value::BigInt(b)) => {
                a.get().cmp(&num_rational::Ratio::from(b.get().clone()))
            }
            (Value::Double(a), Value::BigInt(b)) => {
                total_cmp_f64(*a, b.get().to_f64().unwrap_or(f64::MAX))
            }
            (Value::BigInt(a), Value::Double(b)) => {
                total_cmp_f64(a.get().to_f64().unwrap_or(f64::MAX), *b)
            }
            (Value::Double(a), Value::Ratio(b)) => {
                total_cmp_f64(*a, b.get().to_f64().unwrap_or(f64::MAX))
            }
            (Value::Ratio(a), Value::Double(b)) => {
                total_cmp_f64(a.get().to_f64().unwrap_or(f64::MAX), *b)
            }
            (Value::Long(a), Value::BigDecimal(b)) => {
                let ad = bigdecimal::BigDecimal::from(*a);
                ad.partial_cmp(b.get())
                    .unwrap_or_else(|| ad.to_string().cmp(&b.get().to_string()))
            }
            (Value::BigDecimal(a), Value::Long(b)) => {
                let bd = bigdecimal::BigDecimal::from(*b);
                a.get()
                    .partial_cmp(&bd)
                    .unwrap_or_else(|| a.get().to_string().cmp(&bd.to_string()))
            }
            (Value::Double(a), Value::BigDecimal(b)) => {
                match bigdecimal::BigDecimal::try_from(*a) {
                    Ok(ad) => ad
                        .partial_cmp(b.get())
                        .unwrap_or_else(|| ad.to_string().cmp(&b.get().to_string())),
                    Err(_) => {
                        // NaN or infinity
                        if a.is_nan() {
                            Ordering::Greater
                        } else if *a < 0.0 {
                            Ordering::Less
                        } else {
                            Ordering::Greater
                        }
                    }
                }
            }
            (Value::BigDecimal(a), Value::Double(b)) => {
                match bigdecimal::BigDecimal::try_from(*b) {
                    Ok(bd) => a
                        .get()
                        .partial_cmp(&bd)
                        .unwrap_or_else(|| a.get().to_string().cmp(&bd.to_string())),
                    Err(_) => {
                        if b.is_nan() {
                            Ordering::Less
                        } else if *b < 0.0 {
                            Ordering::Greater
                        } else {
                            Ordering::Less
                        }
                    }
                }
            }
            (Value::BigInt(a), Value::BigDecimal(b)) => {
                let ad = bigdecimal::BigDecimal::from(a.get().clone());
                ad.partial_cmp(b.get())
                    .unwrap_or_else(|| ad.to_string().cmp(&b.get().to_string()))
            }
            (Value::BigDecimal(a), Value::BigInt(b)) => {
                let bd = bigdecimal::BigDecimal::from(b.get().clone());
                a.get()
                    .partial_cmp(&bd)
                    .unwrap_or_else(|| a.get().to_string().cmp(&bd.to_string()))
            }
            (Value::Ratio(a), Value::BigDecimal(b)) => {
                let af = a.get().to_f64().unwrap_or(f64::MAX);
                match bigdecimal::BigDecimal::try_from(af) {
                    Ok(ad) => ad
                        .partial_cmp(b.get())
                        .unwrap_or_else(|| ad.to_string().cmp(&b.get().to_string())),
                    Err(_) => Ordering::Greater,
                }
            }
            (Value::BigDecimal(a), Value::Ratio(b)) => {
                let bf = b.get().to_f64().unwrap_or(f64::MAX);
                match bigdecimal::BigDecimal::try_from(bf) {
                    Ok(bd) => a
                        .get()
                        .partial_cmp(&bd)
                        .unwrap_or_else(|| a.get().to_string().cmp(&bd.to_string())),
                    Err(_) => Ordering::Less,
                }
            }

            // ── Characters ──
            (Value::Char(a), Value::Char(b)) => a.cmp(b),

            // ── Strings ──
            (Value::Str(a), Value::Str(b)) => a.get().cmp(b.get()),

            // ── Symbols ──
            (Value::Symbol(a), Value::Symbol(b)) => cmp_ns_name(
                &a.get().namespace,
                &a.get().name,
                &b.get().namespace,
                &b.get().name,
            ),

            // ── Keywords ──
            (Value::Keyword(a), Value::Keyword(b)) => cmp_ns_name(
                &a.get().namespace,
                &a.get().name,
                &b.get().namespace,
                &b.get().name,
            ),

            // ── Sequential collections: element-by-element ──
            (Value::Vector(a), Value::Vector(b)) => iter_cmp(a.get().iter(), b.get().iter()),
            (Value::List(a), Value::List(b)) => iter_cmp(a.get().iter(), b.get().iter()),

            // ── Sets: compare by size, then elements ──
            (Value::Set(a), Value::Set(b)) => a.count().cmp(&b.count()),

            // ── Maps: compare by size ──
            (Value::Map(a), Value::Map(b)) => a.count().cmp(&b.count()),

            // ── Different types: order by type discriminant for a consistent total order ──
            _ => type_discriminant(self).cmp(&type_discriminant(other)),
        }
    }
}

/// Compare two iterators of Values element-by-element.
fn iter_cmp<'a>(
    mut a: impl Iterator<Item = &'a Value>,
    mut b: impl Iterator<Item = &'a Value>,
) -> Ordering {
    loop {
        match (a.next(), b.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let c = x.cmp(y);
                if c != Ordering::Equal {
                    return c;
                }
            }
        }
    }
}

/// Total ordering for f64: NaN sorts after everything else, otherwise use IEEE total_order.
fn total_cmp_f64(a: f64, b: f64) -> Ordering {
    a.total_cmp(&b)
}

/// Compare namespace-qualified names: namespace first (None < Some), then name.
fn cmp_ns_name(
    ns_a: &Option<Arc<str>>,
    name_a: &Arc<str>,
    ns_b: &Option<Arc<str>>,
    name_b: &Arc<str>,
) -> Ordering {
    match (ns_a, ns_b) {
        (None, None) => name_a.cmp(name_b),
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(a), Some(b)) => a.cmp(b).then_with(|| name_a.cmp(name_b)),
    }
}

/// Assign a stable integer to each Value variant for cross-type ordering.
fn type_discriminant(v: &Value) -> u8 {
    match v {
        Value::WithMeta(inner, _) => type_discriminant(inner),
        Value::Reduced(inner) => type_discriminant(inner),
        Value::Nil => 0,
        Value::Bool(_) => 1,
        Value::Long(_)
        | Value::Double(_)
        | Value::BigInt(_)
        | Value::BigDecimal(_)
        | Value::Ratio(_) => 2,
        Value::Char(_) => 3,
        Value::Str(_) => 4,
        Value::Symbol(_) => 5,
        Value::Keyword(_) => 6,
        Value::List(_) => 7,
        Value::Vector(_) => 8,
        Value::Map(_) => 9,
        Value::Set(_) => 10,
        Value::Queue(_) => 11,
        Value::LazySeq(_) => 12,
        Value::Cons(_) | Value::ChunkedCons(_) => 13,
        Value::NativeFunction(_) => 14,
        Value::BoundFn(_) => 14,
        Value::Fn(_) => 15,
        Value::Macro(_) => 16,
        Value::Var(_) => 17,
        Value::Atom(_) => 18,
        Value::SharedAtom(_) => 46,
        Value::ByteBlob(_) => 47,
        Value::Namespace(_) => 19,
        Value::Protocol(_) => 20,
        Value::ProtocolFn(_) => 21,
        Value::MultiFn(_) => 22,
        Value::Volatile(_) => 23,
        Value::Delay(_) => 24,
        Value::Promise(_) => 25,
        Value::Future(_) => 26,
        Value::Agent(_) => 27,
        Value::TypeInstance(_) => 28,
        Value::BooleanArray(_) => 29,
        Value::ByteArray(_) => 30,
        Value::ShortArray(_) => 31,
        Value::IntArray(_) => 32,
        Value::LongArray(_) => 33,
        Value::CharArray(_) => 34,
        Value::FloatArray(_) => 35,
        Value::DoubleArray(_) => 36,
        Value::ObjectArray(_) => 37,
        Value::Uuid(_) => 38,
        Value::NativeObject(_) => 43,
        Value::Resource(_) => 39,
        Value::TransientMap(_) => 40,
        Value::TransientSet(_) => 41,
        Value::TransientVector(_) => 42,
        Value::Pattern(_) => 43,
        Value::Matcher(_) => 44,
        Value::Error(_) => 45,
    }
}

/// Hash a `BigDecimal` consistently with its numeric equality: values that
/// differ only in scale (`1M`, `1.0M`, `1.00M`, `10E-1M`) must hash equally,
/// so the hash is computed over the canonical form with trailing zeros
/// stripped from the unscaled value and the scale adjusted accordingly.
/// Every zero (any scale, any sign) hashes the same.
fn hash_bigdecimal(d: &bigdecimal::BigDecimal) -> u32 {
    use num_traits::Zero;
    let (mut digits, mut scale) = d.as_bigint_and_exponent();
    if digits.is_zero() {
        return hash_string("0M");
    }
    let ten = BigInt::from(10);
    loop {
        if !(&digits % &ten).is_zero() {
            break;
        }
        digits = &digits / &ten;
        scale -= 1;
    }
    hash_string(&format!("{digits}E{}", -scale))
}
