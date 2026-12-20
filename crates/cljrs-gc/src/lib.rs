//! Garbage collector (default) or region-based allocator (`no-gc` feature) for clojurust.

#![allow(clippy::missing_safety_doc)]
#![allow(private_interfaces)]

use std::ptr::NonNull;

pub mod fiber;
pub mod governor;
pub mod mutator;
pub mod region;
pub mod stats;

#[cfg(not(feature = "no-gc"))]
pub mod cancellation;
#[cfg(not(feature = "no-gc"))]
pub mod config;

#[cfg(feature = "no-gc")]
pub mod alloc_ctx;
#[cfg(feature = "no-gc")]
pub mod static_arena;

pub use governor::{
    Admission, CriticalSection, IsolateAccount, IsolateControl, MemoryCharge, MemoryClass,
    MemoryConfig, MemoryConfigError, MemoryLimitExceeded, MemorySnapshot, PressureLevel,
    ProcessMemoryGovernor, ShedHookId, enter_critical, governor, register_current_isolate,
    resolve_runtime_fault, with_critical,
};
pub use stats::{
    CLJRS_GC_STATS_ENV, GC_STATS, GcStats, GcStatsSnapshot, dump_stats_from_env,
    report as stats_report,
};

// ── Re-exports from active implementation ─────────────────────────────────────

#[cfg(not(feature = "no-gc"))]
pub use cancellation::{
    MutatorGuard, StwGuard, begin_stw, check_cancellation, gc_requested, park_thread,
    register_mutator, registered_threads, request_gc, safepoint, take_gc_request, unpark_thread,
    wait_for_threads_to_park,
};
#[cfg(not(feature = "no-gc"))]
pub use config::{GC_CANCELLATION as CONFIG_CANCELLATION, GcConfig, GcParked};

#[cfg(not(feature = "no-gc"))]
pub use gc_full::{
    AllocRootGuard, GcHeap, HEAP, HeapProxy, alloc_root_mark, push_alloc_frame,
    release_alloc_roots_keeping, retain_in_alloc_frame, trace_thread_alloc_roots,
};
#[cfg(feature = "no-gc")]
pub use nogc_stubs::{
    AllocRootGuard, CONFIG_CANCELLATION, GcConfig, GcHeap, GcParked, HEAP, MutatorGuard, StwGuard,
    alloc_root_mark, begin_stw, check_cancellation, gc_requested, park_thread, push_alloc_frame,
    register_mutator, registered_threads, release_alloc_roots_keeping, request_gc,
    retain_in_alloc_frame, safepoint, take_gc_request, unpark_thread, wait_for_threads_to_park,
};

/// Return `true` if `addr` was allocated by the global `StaticArena`.
///
/// Available only in `no-gc` debug builds.  Downstream crates (`cljrs-value`)
/// use this to implement write-site provenance assertions.
#[cfg(all(feature = "no-gc", debug_assertions))]
pub fn is_static_addr(addr: usize) -> bool {
    static_arena::is_static_addr(addr)
}

// ── Trace trait ───────────────────────────────────────────────────────────────

/// Implemented by every type that can be stored behind a [`GcPtr`].
///
/// The `gc_size_extra` method accounts for heap bytes owned by the value that
/// are NOT captured by `size_of::<GcBox<T>>()` (e.g. `Vec` buffers, `String`
/// capacity, `Form` AST trees stored inline).  The default returns 0, which is
/// correct for primitives and types with no out-of-line heap.
///
/// Rules for implementors of `gc_size_extra`:
/// - Count only bytes THIS value owns and will free when dropped.
/// - Do NOT cross `GcPtr` boundaries — each pointed-to box is counted
///   separately when it is allocated.
pub trait Trace {
    /// Initialize independent no-GC ownership slots after allocation.
    #[cfg(feature = "no-gc")]
    fn init_ownership(&self) {}

    /// Whether this object's managed child references never change after allocation.
    /// No-GC publication can cache their ownership after its first graph walk.
    #[cfg(feature = "no-gc")]
    fn immutable_children(&self) -> bool {
        false
    }

    fn trace(&self, visitor: &mut MarkVisitor);

    fn gc_size_extra(&self) -> usize {
        0
    }
}

// ── Leaf Trace impls ──────────────────────────────────────────────────────────

impl Trace for String {
    fn trace(&self, _: &mut MarkVisitor) {}

    fn gc_size_extra(&self) -> usize {
        self.capacity()
    }
}
impl Trace for i64 {
    fn trace(&self, _: &mut MarkVisitor) {}
}
impl Trace for f64 {
    fn trace(&self, _: &mut MarkVisitor) {}
}
impl Trace for bool {
    fn trace(&self, _: &mut MarkVisitor) {}
}
impl Trace for num_bigint::BigInt {
    fn trace(&self, _: &mut MarkVisitor) {}
}
impl Trace for bigdecimal::BigDecimal {
    fn trace(&self, _: &mut MarkVisitor) {}
}
impl Trace for num_rational::Ratio<num_bigint::BigInt> {
    fn trace(&self, _: &mut MarkVisitor) {}
}
macro_rules! impl_trace_prim_array {
    ($t:ty) => {
        impl Trace for std::sync::Mutex<Vec<$t>> {
            fn trace(&self, _: &mut MarkVisitor) {}
            fn gc_size_extra(&self) -> usize {
                self.lock().unwrap().capacity() * std::mem::size_of::<$t>()
            }
        }
    };
}
impl_trace_prim_array!(i32);
impl_trace_prim_array!(i64);
impl_trace_prim_array!(i16);
impl_trace_prim_array!(i8);
impl_trace_prim_array!(char);
impl_trace_prim_array!(f64);
impl_trace_prim_array!(f32);
impl_trace_prim_array!(bool);

// ── GcVisitor ─────────────────────────────────────────────────────────────────

pub trait GcVisitor {
    fn visit<T: Trace + 'static>(&mut self, ptr: &GcPtr<T>);
}

// =============================================================================
// GC build: GcBox with header, MarkVisitor with grey stack
// =============================================================================

#[cfg(not(feature = "no-gc"))]
pub use self::gc_header::{GcBox, GcBoxHeader};

#[cfg(not(feature = "no-gc"))]
mod gc_header {
    use crate::{MarkVisitor, Trace};
    use std::cell::Cell;

    // Objects start at lives = GC_INITIAL_LIVES - 1.  The mark phase sets
    // lives = GC_INITIAL_LIVES for reachable objects; sweep frees objects
    // whose lives reach 0.  A value of 2 gives exactly one cycle of grace:
    // enough to cover the window between an alloc frame dropping and the
    // next GC safepoint (where VALUE_ROOTS or a new alloc frame re-roots it).
    // 10 was chosen conservatively but keeps 9× more garbage in RAM than
    // necessary, worsening OOM pressure under test suites with many forms.
    pub(crate) const GC_INITIAL_LIVES: u8 = 2;

    #[cfg(debug_assertions)]
    pub(crate) const GC_MAGIC_ALIVE: u64 = 0xCAFE_BABE_DEAD_BEEF;
    #[cfg(debug_assertions)]
    pub(crate) const GC_MAGIC_FREED: u64 = 0xDEAD_DEAD_DEAD_DEAD;

    #[repr(C)]
    pub struct GcBoxHeader {
        #[cfg(debug_assertions)]
        pub(crate) magic: Cell<u64>,
        /// Exact size of the GcBox<T> allocation in bytes.
        pub(crate) size: usize,
        pub(crate) lives: Cell<u8>,
        pub(crate) next: Cell<*mut GcBoxHeader>,
        pub(crate) trace_fn: unsafe fn(*const GcBoxHeader, &mut MarkVisitor),
        pub(crate) drop_fn: unsafe fn(*mut GcBoxHeader),
    }

    impl GcBoxHeader {
        pub(crate) fn new<T: Trace + 'static>(heap_extra: usize) -> Self {
            Self {
                #[cfg(debug_assertions)]
                magic: Cell::new(GC_MAGIC_ALIVE),
                size: std::mem::size_of::<GcBox<T>>() + heap_extra,
                lives: Cell::new(GC_INITIAL_LIVES - 1),
                next: Cell::new(std::ptr::null_mut()),
                trace_fn: trace_gc_box::<T>,
                drop_fn: drop_gc_box::<T>,
            }
        }
    }

    unsafe impl Send for GcBoxHeader {}
    unsafe impl Sync for GcBoxHeader {}

    #[repr(C)]
    pub struct GcBox<T: Trace + 'static> {
        pub(crate) header: GcBoxHeader,
        pub value: T,
    }

    pub(crate) unsafe fn trace_gc_box<T: Trace + 'static>(
        header: *const GcBoxHeader,
        visitor: &mut MarkVisitor,
    ) {
        unsafe {
            let gc_box = header as *const GcBox<T>;
            (*gc_box).value.trace(visitor);
        }
    }

    pub(crate) unsafe fn drop_gc_box<T: Trace + 'static>(header: *mut GcBoxHeader) {
        unsafe {
            #[cfg(debug_assertions)]
            {
                (*header).magic.set(GC_MAGIC_FREED);
            }
            let gc_box = header as *mut GcBox<T>;
            drop(Box::from_raw(gc_box));
        }
    }
}

// =============================================================================
// no-gc build: GcBox without header
// =============================================================================

#[cfg(feature = "no-gc")]
pub use self::nogc_box::GcBox;

#[cfg(feature = "no-gc")]
mod nogc_box {
    use crate::Trace;

    pub(crate) const RELOCATED: u64 = 1 << 63;
    pub(crate) const OWNED: u64 = 1 << 62;
    pub(crate) const ID_MASK: u64 = OWNED - 1;
    static NEXT_IDENTITY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    pub struct GcBox<T: Trace + 'static> {
        pub value: T,
        pub(crate) identity: std::sync::atomic::AtomicU64,
    }
    impl<T: Trace + 'static> GcBox<T> {
        pub(crate) fn new(value: T) -> Self {
            Self {
                value,
                identity: std::sync::atomic::AtomicU64::new(
                    NEXT_IDENTITY
                        .fetch_update(
                            std::sync::atomic::Ordering::Relaxed,
                            std::sync::atomic::Ordering::Relaxed,
                            |id| (id < ID_MASK).then_some(id + 1),
                        )
                        .expect("managed identity space exhausted"),
                ),
            }
        }
    }
}

// =============================================================================
// MarkVisitor: full under GC, stub under no-gc
// =============================================================================

#[cfg(not(feature = "no-gc"))]
#[derive(Default)]
pub struct MarkVisitor {
    pub(crate) grey: Vec<*mut GcBoxHeader>,
    /// Record the immediately reachable headers in `grey` without marking
    /// them (see [`retain_in_alloc_frame`]).
    pub(crate) collect_only: bool,
}

#[cfg(feature = "no-gc")]
#[derive(Default)]
pub struct MarkVisitor {
    retaining: Option<std::collections::HashSet<usize>>,
    collecting: Option<region::RegionLease>,
    pending: Vec<PendingTrace>,
    destination: Option<region::AllocationOwner>,
    completed: Vec<*const std::sync::atomic::AtomicU64>,
}

/// Retain only regions reached by a published value in no-gc mode.
#[cfg(feature = "no-gc")]
pub fn retain_regions_for(value: &impl Trace) {
    let mut visitor = MarkVisitor {
        retaining: Some(Default::default()),
        ..Default::default()
    };
    value.trace(&mut visitor);
    visitor.drain_owned();
}

#[cfg(feature = "no-gc")]
fn leases_for(value: &impl Trace) -> region::RegionLease {
    let mut visitor = MarkVisitor {
        retaining: Some(Default::default()),
        collecting: Some(Default::default()),
        ..Default::default()
    };
    value.trace(&mut visitor);
    visitor.drain_owned();
    visitor.collecting.take().unwrap()
}

#[cfg(not(feature = "no-gc"))]
impl MarkVisitor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn grey_len(&self) -> usize {
        self.grey.len()
    }

    pub unsafe fn mark_header(&mut self, header: *mut GcBoxHeader) {
        use gc_header::GC_INITIAL_LIVES;
        if self.collect_only {
            self.grey.push(header);
            return;
        }
        let h = unsafe { &*header };
        if h.lives.get() < GC_INITIAL_LIVES {
            h.lives.set(GC_INITIAL_LIVES);
            self.grey.push(header);
        }
    }

    pub(crate) fn drain(&mut self) {
        let mut visited = 0usize;
        while let Some(header) = self.grey.pop() {
            visited += 1;
            let h = unsafe { &*header };
            unsafe { (h.trace_fn)(header as *const GcBoxHeader, self) };
        }
        tracing::debug!(target: "gc", "drain visited {} objects", visited);
    }
}

#[cfg(not(feature = "no-gc"))]
impl GcVisitor for MarkVisitor {
    fn visit<T: Trace + 'static>(&mut self, ptr: &GcPtr<T>) {
        use gc_header::GC_INITIAL_LIVES;
        // Region-allocated objects are not on the GC heap; their lifetime is
        // bounded by the enclosing `Region`, not the collector.  Never
        // dereference one here: once the region's scope ends its memory is
        // freed/reused, so the header would be garbage and we'd follow a
        // dangling `trace_fn`.  Live regions are traced as roots separately
        // (see `region::trace_active_regions`), so a region's heap-allocated
        // children are still kept alive.
        if ptr.is_region_alloc() {
            return;
        }
        let raw = ptr.raw();
        if self.collect_only {
            self.grey.push(raw as *mut GcBoxHeader);
            return;
        }
        let header = unsafe { &(*raw).header };
        if header.lives.get() < GC_INITIAL_LIVES {
            header.lives.set(GC_INITIAL_LIVES);
            self.grey.push(raw as *mut GcBoxHeader);
        }
    }
}

#[cfg(feature = "no-gc")]
impl MarkVisitor {
    pub fn grey_len(&self) -> usize {
        0
    }
    pub unsafe fn mark_header(&mut self, _: *mut u8) {}
}

#[cfg(feature = "no-gc")]
struct PendingTrace {
    pointer: *const u8,
    trace: unsafe fn(*const u8, &mut MarkVisitor),
    destination: Option<region::AllocationOwner>,
}
#[cfg(feature = "no-gc")]
impl MarkVisitor {
    fn drain_owned(&mut self) {
        while let Some(pending) = self.pending.pop() {
            self.destination = pending.destination;
            // SAFETY: the collected lease and the producer's scope keep queued objects live.
            unsafe { (pending.trace)(pending.pointer, self) };
        }
        for identity in self.completed.drain(..) {
            // Commit only after the complete graph walk succeeds.
            unsafe { &*identity }.fetch_or(nogc_box::OWNED, std::sync::atomic::Ordering::Release);
        }
    }
}
#[cfg(feature = "no-gc")]
impl GcVisitor for MarkVisitor {
    fn visit<T: Trace + 'static>(&mut self, ptr: &GcPtr<T>) {
        if self.retaining.is_none() {
            return;
        }
        let address = ptr.0.as_ptr() as usize;
        let source = region::RegionLease::for_address(address);
        if let Some(destination) = &self.destination {
            destination.adopt(&source);
        }
        if let Some(lease) = &mut self.collecting {
            lease.extend(&source);
        } else {
            region::retain_containing(address);
        }
        if !self.retaining.as_mut().unwrap().insert(address) {
            return;
        }
        let immutable = ptr.get().immutable_children();
        if immutable
            && unsafe {
                (*ptr.raw())
                    .identity
                    .load(std::sync::atomic::Ordering::Acquire)
                    & nogc_box::OWNED
                    != 0
            }
        {
            return;
        }
        unsafe fn trace<T: Trace + 'static>(raw: *const u8, visitor: &mut MarkVisitor) {
            unsafe { &*(raw as *const T) }.trace(visitor);
        }
        let destination = if immutable {
            self.completed.push(unsafe { &(*ptr.raw()).identity });
            Some(region::AllocationOwner::for_address(address))
        } else {
            self.destination.clone()
        };
        self.pending.push(PendingTrace {
            pointer: ptr.get() as *const T as *const u8,
            trace: trace::<T>,
            destination,
        });
    }
}

// =============================================================================
// GcPtr — always present
// =============================================================================

pub struct GcPtr<T: Trace + 'static>(NonNull<GcBox<T>>);

/// Low pointer bit reserved to mark region-allocated `GcPtr`s in GC builds.
///
/// `GcBox<T>` (a `GcBoxHeader` followed by the value) is always ≥8-byte
/// aligned in GC builds, so bit 0 is free.  Region-allocated pointers set it;
/// GC-heap pointers leave it clear.  This lets the mark phase distinguish a
/// region object from a heap object **without dereferencing it** — essential,
/// because a region whose scope has ended leaves dangling pointers whose
/// headers point at freed (or reused) memory.
#[cfg(not(feature = "no-gc"))]
pub(crate) const REGION_PTR_TAG: usize = 1;

/// A governed allocation the process governor refused.  Returns ownership of
/// the value, so dropping the error releases whatever memory it owns.
pub struct AllocError<T> {
    value: T,
    error: MemoryLimitExceeded,
}

impl<T> AllocError<T> {
    /// The refusal.
    pub fn error(&self) -> MemoryLimitExceeded {
        self.error
    }

    /// Take back the value that was not allocated.
    pub fn into_inner(self) -> T {
        self.value
    }

    /// Split into the value and the refusal.
    pub fn into_parts(self) -> (T, MemoryLimitExceeded) {
        (self.value, self.error)
    }
}

impl<T> std::fmt::Debug for AllocError<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AllocError")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl<T> std::fmt::Display for AllocError<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl<T> std::error::Error for AllocError<T> {}

impl<T> From<AllocError<T>> for MemoryLimitExceeded {
    fn from(e: AllocError<T>) -> Self {
        e.error
    }
}

impl<T: Trace + 'static> GcPtr<T> {
    /// Allocate `value`.  Infallible: in strict mode a refused allocation
    /// uses the critical reserve and raises the thread's runtime fault,
    /// which the next evaluation safepoint resolves (see
    /// [`governor`](crate::governor) and [`Self::try_new`]).
    #[cfg(not(feature = "no-gc"))]
    pub fn new(value: T) -> Self {
        gc_full::HEAP.alloc(value)
    }

    #[cfg(feature = "no-gc")]
    pub fn new(value: T) -> Self {
        alloc_ctx::alloc_in_ctx(value)
    }

    /// Allocate `value`, or return it with the refusal if the process
    /// governor cannot admit its bytes.  The governor is consulted before
    /// the object exists; a refusal changes no counter.  Observe-only mode
    /// never refuses.
    ///
    /// In `no-gc` builds the governor is asked only when the active region
    /// or the static arena must add a chunk; an object that fits in memory
    /// already charged is never refused.
    pub fn try_new(value: T) -> Result<Self, AllocError<T>> {
        #[cfg(not(feature = "no-gc"))]
        {
            let bytes = std::mem::size_of::<GcBox<T>>() + value.gc_size_extra();
            match governor::try_reserve_current(bytes) {
                Ok(()) => Ok(Self::new(value)),
                Err(error) => Err(AllocError { value, error }),
            }
        }
        #[cfg(feature = "no-gc")]
        {
            alloc_ctx::try_alloc_in_ctx(value)
        }
    }

    /// Allocate `value` for runtime control work (error reporting, shutdown):
    /// the allocation may use the critical reserve and never raises a
    /// runtime fault.
    pub fn new_critical(value: T) -> Self {
        let _section = governor::enter_critical();
        Self::new(value)
    }

    /// The untagged `GcBox<T>` address.  In GC builds this masks off the
    /// region-provenance tag bit; in no-gc builds pointers are never tagged.
    #[inline]
    fn raw(&self) -> *mut GcBox<T> {
        #[cfg(not(feature = "no-gc"))]
        {
            (self.0.as_ptr() as usize & !REGION_PTR_TAG) as *mut GcBox<T>
        }
        #[cfg(feature = "no-gc")]
        {
            self.0.as_ptr()
        }
    }

    /// `true` if this pointer was bump-allocated in a [`region::Region`]
    /// rather than the GC heap.  Region objects are not GC-managed.
    #[cfg(not(feature = "no-gc"))]
    #[inline]
    pub fn is_region_alloc(&self) -> bool {
        (self.0.as_ptr() as usize & REGION_PTR_TAG) != 0
    }

    /// Construct a region-tagged pointer from a raw `GcBox<T>` allocated in a
    /// bump region.
    ///
    /// # Safety
    /// `raw` must be a valid, non-null, ≥8-aligned `GcBox<T>` whose header was
    /// initialised by [`region::Region::alloc`].
    #[cfg(not(feature = "no-gc"))]
    #[inline]
    pub(crate) unsafe fn from_region_raw(raw: *mut GcBox<T>) -> Self {
        GcPtr(unsafe { NonNull::new_unchecked((raw as usize | REGION_PTR_TAG) as *mut GcBox<T>) })
    }

    pub fn get(&self) -> &T {
        #[cfg(all(debug_assertions, not(feature = "no-gc")))]
        {
            use gc_header::GC_MAGIC_ALIVE;
            let header = unsafe { &(*self.raw()).header };
            assert_eq!(
                header.magic.get(),
                GC_MAGIC_ALIVE,
                "GcPtr::get() on freed object! magic={:#x}",
                header.magic.get(),
            );
        }
        unsafe { &(*self.raw()).value }
    }

    #[cfg(not(feature = "no-gc"))]
    pub fn get_mut(&mut self) -> &mut T {
        #[cfg(all(debug_assertions, not(feature = "no-gc")))]
        {
            use gc_header::GC_MAGIC_ALIVE;
            let header = unsafe { &(*self.raw()).header };
            assert_eq!(
                header.magic.get(),
                GC_MAGIC_ALIVE,
                "GcPtr::get_mut() on freed object! magic={:#x}",
                header.magic.get(),
            );
        }
        unsafe { &mut (*self.raw()).value }
    }

    /// Mutate an object and refresh its backing ownership when the guard drops.
    #[cfg(feature = "no-gc")]
    pub fn get_mut(&mut self) -> GcMut<'_, T> {
        unsafe { &(*self.raw()).identity }
            .fetch_and(!nogc_box::OWNED, std::sync::atomic::Ordering::Relaxed);
        GcMut { pointer: self }
    }

    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        a.0 == b.0
    }

    /// Compare logical object identity, including relocated immutable scalar boxes.
    pub fn identity_eq(a: &Self, b: &Self) -> bool {
        #[cfg(feature = "no-gc")]
        {
            unsafe {
                (*a.raw())
                    .identity
                    .load(std::sync::atomic::Ordering::Relaxed)
                    & nogc_box::ID_MASK
                    == (*b.raw())
                        .identity
                        .load(std::sync::atomic::Ordering::Relaxed)
                        & nogc_box::ID_MASK
            }
        }
        #[cfg(not(feature = "no-gc"))]
        {
            Self::ptr_eq(a, b)
        }
    }

    /// Allocate a root in a separate region sized to its box.
    /// The caller's scope owns the result; invocation and static destinations retain their rules.
    pub fn new_isolated(value: T) -> Self {
        #[cfg(feature = "no-gc")]
        if !alloc_ctx::is_static_context() && !alloc_ctx::invocation_is_active() {
            let mut scratch =
                alloc_ctx::ScratchGuard::with_capacity(std::mem::size_of::<GcBox<T>>() + 32);
            let pointer = Self::new(value);
            let lease = region::RegionLease::for_address(pointer.raw() as usize);
            region::AllocationOwner::for_address(pointer.raw() as usize)
                .adopt(&region::RegionLease::for_value(pointer.get()));
            scratch.pop_for_return();
            lease.protect_current();
            return pointer;
        }
        Self::new(value)
    }

    /// Relocate an immutable value while preserving its logical identity.
    ///
    /// # Safety
    /// `value` must represent the same immutable object, including the identities of its children.
    #[cfg(feature = "no-gc")]
    pub unsafe fn relocate_immutable(&self, value: T) -> Self {
        let copy = Self::new(value);
        unsafe {
            (*copy.raw()).identity.store(
                ((*self.raw())
                    .identity
                    .load(std::sync::atomic::Ordering::Relaxed)
                    & nogc_box::ID_MASK)
                    | nogc_box::RELOCATED,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        copy
    }

    /// True if this immutable box was relocated for compact storage.
    #[cfg(feature = "no-gc")]
    pub fn is_relocated_immutable(&self) -> bool {
        unsafe {
            (*self.raw())
                .identity
                .load(std::sync::atomic::Ordering::Relaxed)
                & nogc_box::RELOCATED
                != 0
        }
    }

    /// Copy an immutable scalar into the current allocation destination.
    ///
    /// # Safety
    /// The pointee must be immutable, and its clone must represent the same
    /// value without mutable state. Both allocations retain one logical identity.
    #[cfg(feature = "no-gc")]
    pub unsafe fn clone_immutable(&self) -> Self
    where
        T: Clone,
    {
        let copy = Self::new(self.get().clone());
        unsafe {
            (*copy.raw()).identity.store(
                ((*self.raw())
                    .identity
                    .load(std::sync::atomic::Ordering::Relaxed)
                    & nogc_box::ID_MASK)
                    | nogc_box::RELOCATED,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        copy
    }

    /// Return `true` for static storage or a permanently retained backing scope.
    ///
    /// Available in no-gc builds for publication decisions and
    /// write-site assertions in `Atom::reset` / `Var::bind` to catch
    /// region-local values being stored in program-lifetime containers.
    #[cfg(feature = "no-gc")]
    pub fn is_static_alloc(&self) -> bool {
        alloc_ctx::invocation_is_active()
            || static_arena::is_static_addr(self.0.as_ptr() as usize)
            || region::is_permanent_address(self.0.as_ptr() as usize)
    }
}

/// Mutable no-GC access that refreshes child ownership before releasing the borrow.
#[cfg(feature = "no-gc")]
pub struct GcMut<'a, T: Trace + 'static> {
    pointer: &'a mut GcPtr<T>,
}
#[cfg(feature = "no-gc")]
impl<T: Trace + 'static> std::ops::Deref for GcMut<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.pointer.get()
    }
}
#[cfg(feature = "no-gc")]
impl<T: Trace + 'static> std::ops::DerefMut for GcMut<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut (*self.pointer.raw()).value }
    }
}
#[cfg(feature = "no-gc")]
impl<T: Trace + 'static> Drop for GcMut<'_, T> {
    fn drop(&mut self) {
        if !alloc_ctx::invocation_is_active() {
            region::AllocationOwner::for_address(self.pointer.raw() as usize)
                .adopt(&region::RegionLease::for_value(self.pointer.get()));
        }
    }
}

impl<T: Trace + 'static> Clone for GcPtr<T> {
    fn clone(&self) -> Self {
        GcPtr(self.0)
    }
}

impl<T: Trace + 'static + std::fmt::Debug> std::fmt::Debug for GcPtr<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        unsafe { (*self.raw()).value.fmt(f) }
    }
}

impl<T: Trace + 'static> Drop for GcPtr<T> {
    fn drop(&mut self) {}
}

// =============================================================================
// StaticGcPtr — Send+Sync pointer to program-lifetime data
// =============================================================================

/// A raw pointer to a value that lives for the entire program lifetime.
///
/// Backed by the global `StaticArena` (in `no-gc` builds) or by `Box::leak`
/// (in GC builds).  Either way the pointee is never freed and never moved, so
/// it is safe to share across isolate threads.
///
/// `StaticGcPtr<T>` wraps `*const T` — it does **not** involve a `GcBox`
/// header — so it is independent of the GC build mode and carries no GC
/// overhead.
///
/// `StaticGcPtr<T>` is `Send`/`Sync` only when `T: Sync`, because all copies
/// share the same pointee.  A pointer to a type with unsynchronised interior
/// mutability cannot cross threads:
///
/// ```compile_fail
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<cljrs_gc::StaticGcPtr<std::cell::Cell<u8>>>();
/// ```
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<cljrs_gc::StaticGcPtr<std::cell::Cell<u8>>>();
/// ```
pub struct StaticGcPtr<T: 'static>(NonNull<T>);

// SAFETY: program-lifetime allocations are never moved or freed, so a
// `StaticGcPtr<T>` behaves exactly like a `&'static T`: every copy hands out
// shared `&T` borrows of one pointee, and the pointee is never dropped.  Like
// `&T`, it is therefore `Send` and `Sync` only when `T: Sync`; without that
// bound a `Cell` (or any other unsynchronised interior mutability) stored
// here could be mutated from two threads at once (issue #553).
unsafe impl<T: Sync + 'static> Send for StaticGcPtr<T> {}
unsafe impl<T: Sync + 'static> Sync for StaticGcPtr<T> {}

impl<T: 'static> StaticGcPtr<T> {
    /// Borrow the contained value.
    pub fn get(&self) -> &T {
        // SAFETY: pointer is program-lifetime, always valid.
        unsafe { self.0.as_ref() }
    }

    /// Pointer equality: `true` iff both `StaticGcPtr`s point to the exact
    /// same allocation (i.e. the same interned entry).
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        a.0 == b.0
    }
}

impl<T: 'static> Clone for StaticGcPtr<T> {
    fn clone(&self) -> Self {
        StaticGcPtr(self.0)
    }
}

impl<T: 'static + std::fmt::Debug> std::fmt::Debug for StaticGcPtr<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        unsafe { self.0.as_ref().fmt(f) }
    }
}

/// Allocate `value` as program-lifetime memory and return a [`StaticGcPtr`].
///
/// In `no-gc` builds the allocation comes from the global bump-allocated
/// `StaticArena` (never freed, no GC header overhead).  In GC builds
/// `Box::leak` is used instead — the memory lives until the process exits.
/// Either way the governor records the bytes under `MemoryClass::Static`
/// (arena chunks in `no-gc` builds; `size_of::<T>()` in GC builds).
pub fn static_alloc<T: 'static>(value: T) -> StaticGcPtr<T> {
    static_alloc_inner(value)
}

/// Fallible [`static_alloc`]: return the value with the refusal if the
/// governor cannot admit it.  In `no-gc` builds the governor is asked only
/// when the arena must add a chunk.
pub fn try_static_alloc<T: 'static>(value: T) -> Result<StaticGcPtr<T>, AllocError<T>> {
    #[cfg(not(feature = "no-gc"))]
    {
        match governor::governor()
            .try_charge_permanent(governor::MemoryClass::Static, std::mem::size_of::<T>())
        {
            Ok(()) => Ok(StaticGcPtr(NonNull::from(Box::leak(Box::new(value))))),
            Err(error) => Err(AllocError { value, error }),
        }
    }
    #[cfg(feature = "no-gc")]
    {
        static_arena::static_arena().try_alloc_val(value)
    }
}

fn static_alloc_inner<T: 'static>(value: T) -> StaticGcPtr<T> {
    #[cfg(feature = "no-gc")]
    {
        static_arena::static_alloc_val(value)
    }
    #[cfg(not(feature = "no-gc"))]
    {
        governor::governor()
            .charge_permanent(governor::MemoryClass::Static, std::mem::size_of::<T>());
        StaticGcPtr(NonNull::from(Box::leak(Box::new(value))))
    }
}

// =============================================================================
// Full GC implementation (default build)
// =============================================================================

#[cfg(not(feature = "no-gc"))]
mod gc_full {
    use std::cell::RefCell;
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::config::GcConfig;
    use crate::gc_header::GC_INITIAL_LIVES;
    use crate::{GcBox, GcBoxHeader, GcPtr, MarkVisitor, Trace};

    type RootTracer = Box<dyn Fn(&mut MarkVisitor)>;

    pub struct GcHeap {
        inner: Mutex<GcHeapInner>,
        config: Mutex<Option<Arc<GcConfig>>>,
        memory_in_use: AtomicUsize,
        total_allocated_bytes: AtomicUsize,
        root_tracers: Mutex<Vec<RootTracer>>,
        gc_suppressed: std::sync::atomic::AtomicBool,
        /// memory_in_use threshold above which GC is re-enabled after a
        /// zero-yield collection.  The headroom doubles on each consecutive
        /// zero-yield cycle (exponential backoff, capped at soft_limit) so a
        /// long computation where all objects are live doesn't spin in a
        /// constant GC storm of O(N) sweeps.  Resets to the base headroom
        /// (soft_limit / 10) once GC actually frees something.
        suppressed_threshold: AtomicUsize,
        /// Current headroom used for exponential backoff after zero-yield cycles.
        zero_yield_headroom: AtomicUsize,
    }

    struct GcHeapInner {
        head: *mut GcBoxHeader,
        count: usize,
        total_allocated: usize,
        total_freed: usize,
    }

    unsafe impl Send for GcHeapInner {}

    impl GcHeapInner {
        const fn new() -> Self {
            Self {
                head: std::ptr::null_mut(),
                count: 0,
                total_allocated: 0,
                total_freed: 0,
            }
        }
    }

    unsafe impl Sync for GcHeap {}

    impl Default for GcHeap {
        fn default() -> Self {
            Self::new()
        }
    }

    /// Parse a megabyte limit from a (raw) environment value into a byte count,
    /// falling back to `default` (and warning) on malformed input rather than
    /// panicking on user misconfiguration. `value` is `None` when the variable
    /// is unset. Saturates instead of overflowing on absurdly large values.
    pub(crate) fn parse_limit_mb(var: &str, value: Option<&str>, default: usize) -> usize {
        match value {
            Some(s) => match s.trim().parse::<usize>() {
                Ok(mb) => mb.saturating_mul(1024 * 1024),
                Err(_) => {
                    eprintln!(
                        "[gc] warning: ignoring invalid {var}={s:?} (expected a number of megabytes)"
                    );
                    default
                }
            },
            None => default,
        }
    }

    impl GcHeap {
        pub const fn new() -> Self {
            Self {
                inner: Mutex::new(GcHeapInner::new()),
                config: Mutex::new(None),
                memory_in_use: AtomicUsize::new(0),
                total_allocated_bytes: AtomicUsize::new(0),
                root_tracers: Mutex::new(Vec::new()),
                gc_suppressed: std::sync::atomic::AtomicBool::new(false),
                suppressed_threshold: AtomicUsize::new(0),
                zero_yield_headroom: AtomicUsize::new(0),
            }
        }

        pub fn set_config(&self, config: Arc<GcConfig>) {
            *self.config.lock().unwrap() = Some(config);
        }

        pub fn set_config_from_env(&self) {
            #[cfg(not(target_arch = "wasm32"))]
            let default_soft_limit: usize = (system_memory::total() / 3) as usize;
            #[cfg(target_arch = "wasm32")]
            let default_soft_limit: usize = 64 * 1024 * 1024;

            let soft_limit_mb = parse_limit_mb(
                "CLJRS_GC_SOFT_LIMIT_MB",
                std::env::var("CLJRS_GC_SOFT_LIMIT_MB").ok().as_deref(),
                default_soft_limit,
            );
            let mut hard_limit_mb = parse_limit_mb(
                "CLJRS_GC_HARD_LIMIT_MB",
                std::env::var("CLJRS_GC_HARD_LIMIT_MB").ok().as_deref(),
                soft_limit_mb,
            );
            if hard_limit_mb < soft_limit_mb {
                eprintln!(
                    "[gc] warning: CLJRS_GC_HARD_LIMIT_MB is below CLJRS_GC_SOFT_LIMIT_MB; using the soft limit for both"
                );
                hard_limit_mb = soft_limit_mb;
            }
            self.set_config(Arc::new(GcConfig::with_limits(
                soft_limit_mb,
                hard_limit_mb,
            )));
        }

        pub fn register_root_tracer(&self, tracer: impl Fn(&mut MarkVisitor) + 'static) {
            self.root_tracers.lock().unwrap().push(Box::new(tracer));
        }

        pub fn trace_registered_roots(&self, visitor: &mut MarkVisitor) {
            let tracers = self.root_tracers.lock().unwrap();
            for tracer in tracers.iter() {
                tracer(visitor);
            }
        }

        pub fn memory_in_use(&self) -> usize {
            self.memory_in_use.load(Ordering::Relaxed)
        }

        #[cfg(test)]
        pub fn set_memory_in_use(&self, bytes: usize) {
            self.memory_in_use.store(bytes, Ordering::Relaxed);
        }

        pub fn alloc<T: Trace + 'static>(&self, value: T) -> GcPtr<T> {
            crate::cancellation::safepoint();
            let heap_extra = value.gc_size_extra();
            let gc_box = Box::new(GcBox {
                header: GcBoxHeader::new::<T>(heap_extra),
                value,
            });
            let obj_size = gc_box.header.size; // GcBox<T> size + gc_size_extra()
            let raw: *mut GcBox<T> = Box::into_raw(gc_box);
            {
                let mut inner = self.inner.lock().unwrap();
                unsafe {
                    (*raw).header.next.set(inner.head);
                    inner.head = raw as *mut GcBoxHeader;
                }
                inner.count += 1;
                inner.total_allocated += 1;
            }
            self.total_allocated_bytes
                .fetch_add(obj_size, Ordering::Relaxed);
            // The account batches the allocation statistics; record them
            // directly only during thread-local teardown.
            if crate::governor::with_current_account(|a| a.charge(obj_size)).is_none() {
                crate::stats::GC_STATS.record_gc_alloc(obj_size);
            }
            let current_usage =
                self.memory_in_use.fetch_add(obj_size, Ordering::Relaxed) + obj_size;

            if let Some(config) = self.config.lock().unwrap().as_ref()
                && config.soft_limit_exceeded(current_usage)
            {
                if self.gc_suppressed.load(Ordering::Relaxed) {
                    // Suppression active: only re-enable GC once memory has
                    // grown past the threshold set by the last zero-yield
                    // collection (current_memory + soft_limit/10).
                    let threshold = self.suppressed_threshold.load(Ordering::Relaxed);
                    if current_usage > threshold {
                        self.gc_suppressed.store(false, Ordering::Relaxed);
                        crate::cancellation::request_gc();
                    }
                } else {
                    crate::cancellation::request_gc();
                }
            }

            register_alloc(raw as *mut GcBoxHeader);
            GcPtr(unsafe { NonNull::new_unchecked(raw) })
        }

        pub fn collect<F: FnOnce(&mut MarkVisitor)>(&self, trace_roots: F) {
            let _pause = crate::fiber::gc_pause();
            let pre_count = self.inner.lock().unwrap().count;
            let pre_memory = self.memory_in_use.load(Ordering::Relaxed);
            tracing::debug!(
                target: "gc",
                "starting collection: {} objects, ~{} bytes in use",
                pre_count,
                pre_memory
            );
            let mark_start = web_time::Instant::now();
            let mut visitor = MarkVisitor::new();
            trace_roots(&mut visitor);
            crate::mutator::trace_suspended(&mut visitor);
            // Active bump regions are additional roots: a live region object
            // may hold `GcPtr`s into the heap, and those heap objects must not
            // be collected while the region can still reach them.  The mark
            // phase skips region objects themselves (they are not heap-managed),
            // so we trace their children here instead.
            crate::region::trace_active_regions(&mut visitor);
            // Retired (poisoned) regions are immortal roots: their objects may
            // still be referenced and may hold `GcPtr`s into the heap.
            crate::region::trace_retired_regions(&mut visitor);
            tracing::debug!(
                target: "gc",
                "starting drain with {} grey objects",
                visitor.grey.len()
            );
            visitor.drain();
            let mark_elapsed = mark_start.elapsed();

            let sweep_start = web_time::Instant::now();
            let mut inner = self.inner.lock().unwrap();
            let mut live: Vec<*mut GcBoxHeader> = Vec::with_capacity(inner.count);
            let mut dead: Vec<*mut GcBoxHeader> = Vec::new();
            // Bytes of objects with lives==0 that will be freed now.
            let mut freed_bytes: usize = 0;
            // Bytes of unreachable objects whose grace period ends with this
            // cycle: the next collection frees them unless they are re-rooted.
            let mut pending_bytes: usize = 0;
            let mut current = inner.head;
            while !current.is_null() {
                let header = unsafe { &*current };
                let next = header.next.get();
                let lives = header.lives.get();
                let obj_size = header.size;
                if lives >= GC_INITIAL_LIVES {
                    // Marked reachable this cycle — reset grace counter.
                    header.lives.set(GC_INITIAL_LIVES - 1);
                    live.push(current);
                } else if lives > 0 {
                    // In grace period (unreachable but not yet freed).
                    header.lives.set(lives - 1);
                    if lives == 1 {
                        pending_bytes += obj_size;
                    }
                    live.push(current);
                } else {
                    // Grace period exhausted — collect now.
                    freed_bytes += obj_size;
                    dead.push(current);
                }
                current = next;
            }
            let freed_count = dead.len();
            for ptr in dead {
                let header = unsafe { &*ptr };
                unsafe { (header.drop_fn)(ptr) };
                inner.count -= 1;
                inner.total_freed += 1;
            }
            inner.head = std::ptr::null_mut();
            for ptr in live {
                let header = unsafe { &*ptr };
                header.next.set(inner.head);
                inner.head = ptr;
            }
            // Decrement memory_in_use by the bytes actually freed.  All heap
            // objects (live + grace-period) remain counted; only physically
            // freed objects are subtracted.  This keeps memory pressure
            // accurate so GC fires again when the heap genuinely grows.
            self.memory_in_use.fetch_sub(freed_bytes, Ordering::Relaxed);
            let sweep_elapsed = sweep_start.elapsed();
            let post_memory = self.memory_in_use.load(Ordering::Relaxed);
            crate::governor::with_current_account(|a| {
                a.release(freed_bytes);
                a.record_collection(crate::governor::CollectionReport {
                    bytes_before: pre_memory,
                    bytes_after: post_memory,
                    bytes_returned: freed_bytes,
                    bytes_pending: pending_bytes,
                    duration: mark_elapsed + sweep_elapsed,
                });
            });
            crate::stats::GC_STATS.record_gc_pause(
                mark_elapsed + sweep_elapsed,
                freed_count as u64,
                freed_bytes as u64,
            );
            tracing::debug!(
                target: "gc",
                "collection complete: freed {} (~{} bytes), {} remaining (~{} bytes, ~{} pending), mark={:.2?} sweep={:.2?}",
                freed_count,
                freed_bytes,
                inner.count,
                post_memory,
                pending_bytes,
                mark_elapsed,
                sweep_elapsed
            );
            if freed_count == 0 && pending_bytes == 0 {
                // Zero-yield collection: exponential-backoff suppression.
                // Objects that only entered their grace period this cycle do
                // not count as zero yield: the next collection frees them, and
                // suppressing it would keep that garbage until the heap grows
                // by another headroom.
                // Each consecutive zero-yield cycle doubles the headroom before
                // the next GC attempt (capped at soft_limit/4).  This prevents a
                // GC storm during deep recursion where all objects are live —
                // without backoff, GC fires every soft_limit/10 bytes, tracing
                // the entire live set O(N) times to no benefit.
                // The headroom resets to soft_limit/10 when GC frees something.
                // Cap at soft_limit/4 (not soft_limit) so that GC still fires
                // frequently enough to catch short-lived test allocations after
                // a long namespace-loading phase of zero-yield cycles.
                let soft_limit = self
                    .config
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|c| c.soft_limit())
                    .unwrap_or(64 * 1024 * 1024);
                let base_headroom = (soft_limit / 10).max(1);
                let max_headroom = (soft_limit / 4).max(base_headroom);
                let prev_headroom = self.zero_yield_headroom.load(Ordering::Relaxed);
                let headroom = if prev_headroom == 0 {
                    base_headroom
                } else {
                    prev_headroom.saturating_mul(2).min(max_headroom)
                };
                self.zero_yield_headroom.store(headroom, Ordering::Relaxed);
                self.suppressed_threshold
                    .store(post_memory + headroom, Ordering::Relaxed);
                self.gc_suppressed.store(true, Ordering::Relaxed);
            } else {
                // GC freed something: reset exponential backoff.
                self.zero_yield_headroom.store(0, Ordering::Relaxed);
                self.gc_suppressed.store(false, Ordering::Relaxed);
            }
        }

        pub fn count(&self) -> usize {
            self.inner.lock().unwrap().count
        }
        pub fn total_allocated(&self) -> usize {
            self.inner.lock().unwrap().total_allocated
        }
        pub fn total_freed(&self) -> usize {
            self.inner.lock().unwrap().total_freed
        }

        pub fn collect_auto(&self) -> bool {
            tracing::debug!(target: "gc", "automatic collection requested");
            let Some(_stw_guard) = crate::cancellation::begin_stw() else {
                tracing::debug!(target: "gc", "automatic collection skipped");
                return false;
            };
            self.collect(|visitor| self.trace_registered_roots(visitor));
            true
        }
    }

    thread_local! {
        static ISOLATE_HEAP: GcHeap = const { GcHeap::new() };
    }

    /// Zero-sized proxy that dispatches all heap operations to the calling
    /// thread's [`GcHeap`] via the `ISOLATE_HEAP` thread-local.
    ///
    /// This means every isolate (OS thread) owns an independent heap; GC runs
    /// fully in parallel on different threads with no cross-isolate coordination.
    pub struct HeapProxy;

    impl HeapProxy {
        pub fn alloc<T: Trace + 'static>(&self, value: T) -> GcPtr<T> {
            ISOLATE_HEAP.with(|h| h.alloc(value))
        }

        pub fn set_config(&self, config: Arc<GcConfig>) {
            ISOLATE_HEAP.with(|h| h.set_config(config));
        }

        pub fn set_config_from_env(&self) {
            ISOLATE_HEAP.with(|h| h.set_config_from_env());
        }

        pub fn register_root_tracer(&self, tracer: impl Fn(&mut MarkVisitor) + 'static) {
            ISOLATE_HEAP.with(|h| h.register_root_tracer(tracer));
        }

        pub fn trace_registered_roots(&self, visitor: &mut MarkVisitor) {
            ISOLATE_HEAP.with(|h| h.trace_registered_roots(visitor));
        }

        pub fn memory_in_use(&self) -> usize {
            ISOLATE_HEAP.with(|h| h.memory_in_use())
        }

        pub fn count(&self) -> usize {
            ISOLATE_HEAP.with(|h| h.count())
        }

        pub fn total_allocated(&self) -> usize {
            ISOLATE_HEAP.with(|h| h.total_allocated())
        }

        pub fn total_freed(&self) -> usize {
            ISOLATE_HEAP.with(|h| h.total_freed())
        }

        pub fn collect<F: FnOnce(&mut MarkVisitor)>(&self, trace_roots: F) {
            ISOLATE_HEAP.with(|h| h.collect(trace_roots));
        }

        pub fn collect_auto(&self) -> bool {
            ISOLATE_HEAP.with(|h| h.collect_auto())
        }

        #[cfg(test)]
        pub fn set_memory_in_use(&self, bytes: usize) {
            ISOLATE_HEAP.with(|h| h.set_memory_in_use(bytes));
        }
    }

    // SAFETY: HeapProxy is zero-sized; all state lives in a thread-local GcHeap.
    // The Send + Sync impls are needed so `pub static HEAP: HeapProxy` is valid.
    unsafe impl Sync for HeapProxy {}

    pub static HEAP: HeapProxy = HeapProxy;

    thread_local! {
        pub(crate) static ALLOC_ROOTS: RefCell<Vec<*mut GcBoxHeader>> = const { RefCell::new(Vec::new()) };
    }
    crate::mutator_slot!("cljrs-gc/ALLOC_ROOTS", refcell ALLOC_ROOTS: Vec<*mut GcBoxHeader>, trace trace_saved_alloc_roots);

    fn trace_saved_alloc_roots(roots: &Vec<*mut GcBoxHeader>, visitor: &mut MarkVisitor) {
        for &header in roots {
            // SAFETY: the detached mutator owns the still-live allocation frame.
            unsafe { visitor.mark_header(header) };
        }
    }

    pub struct AllocRootGuard {
        saved_len: usize,
    }

    impl AllocRootGuard {
        /// Unroot every allocation made since this frame was pushed, keeping
        /// the frame open for further allocations.  Equivalent to dropping
        /// the guard and pushing a new frame at the same depth.
        pub fn release(&self) {
            ALLOC_ROOTS.with(|roots| roots.borrow_mut().truncate(self.saved_len));
        }
    }

    impl Drop for AllocRootGuard {
        fn drop(&mut self) {
            self.release();
        }
    }

    /// The current depth of the allocation-root stack.
    ///
    /// For compiled code, which cannot hold an [`AllocRootGuard`]: take a mark,
    /// run, then pass it to [`release_alloc_roots_keeping`].
    pub fn alloc_root_mark() -> usize {
        ALLOC_ROOTS.with(|roots| roots.borrow().len())
    }

    /// Unroot every allocation made since `mark`, except the boxes whose value
    /// is one of `keep` (at most 64 are considered).
    ///
    /// Bit `i` of the result is set when `keep[i]` named such a box, which then
    /// stays rooted. A clear bit means `keep[i]` is not a box allocated since
    /// `mark` (it may be older, static, region-allocated, or a pointer into
    /// another object's storage): the caller must copy the value into rooted
    /// storage before its next safepoint.
    pub fn release_alloc_roots_keeping<T: Trace + 'static>(mark: usize, keep: &[*const T]) -> u64 {
        let offset = std::mem::offset_of!(GcBox<T>, value);
        let keep = &keep[..keep.len().min(64)];
        let all = keep
            .len()
            .checked_sub(1)
            .map_or(0, |n| u64::MAX >> (63 - n));
        ALLOC_ROOTS.with(|roots| {
            let mut roots = roots.borrow_mut();
            if mark >= roots.len() {
                return 0;
            }
            let mut found = 0u64;
            let mut kept = [std::ptr::null_mut::<GcBoxHeader>(); 64];
            let mut n_kept = 0;
            // Newest first: a result is usually the last thing allocated.
            for &header in roots[mark..].iter().rev() {
                if found == all {
                    break;
                }
                let value = header as usize + offset;
                let mut matched = false;
                for (i, ptr) in keep.iter().enumerate() {
                    if *ptr as usize == value {
                        found |= 1 << i;
                        matched = true;
                    }
                }
                if matched && n_kept < kept.len() {
                    kept[n_kept] = header;
                    n_kept += 1;
                }
            }
            roots.truncate(mark);
            roots.extend_from_slice(&kept[..n_kept]);
            found
        })
    }

    pub fn push_alloc_frame() -> AllocRootGuard {
        let saved_len = ALLOC_ROOTS.with(|roots| roots.borrow().len());
        AllocRootGuard { saved_len }
    }

    fn register_alloc(header: *mut GcBoxHeader) {
        ALLOC_ROOTS.with(|roots| roots.borrow_mut().push(header));
    }

    /// Root the objects `value` refers to directly in the current allocation
    /// frame, as if they had just been allocated there.
    ///
    /// A callee that scopes its own allocations in a frame unroots them when
    /// it returns. A native caller that keeps the result only in Rust storage
    /// (e.g. buffering keys across further callbacks) uses this to keep it
    /// alive until the caller's own frame ends. Only the immediate references
    /// are recorded, and their mark state is left untouched; a collection
    /// traces their children from these roots as usual.
    pub fn retain_in_alloc_frame(value: &impl Trace) {
        let mut visitor = MarkVisitor {
            grey: Vec::new(),
            collect_only: true,
        };
        value.trace(&mut visitor);
        ALLOC_ROOTS.with(|roots| roots.borrow_mut().extend(visitor.grey));
    }

    pub fn trace_thread_alloc_roots(visitor: &mut MarkVisitor) {
        ALLOC_ROOTS.with(|roots| {
            let roots = roots.borrow();
            for &header in roots.iter() {
                unsafe { visitor.mark_header(header) };
            }
        });
    }
}

// =============================================================================
// no-gc stubs
// =============================================================================

#[cfg(feature = "no-gc")]
mod nogc_stubs {
    use crate::MarkVisitor;
    use std::sync::Arc;

    #[derive(Debug, Clone)]
    pub struct GcConfig;
    impl GcConfig {
        pub fn new() -> Self {
            Self
        }
        pub fn with_hard_limit(_: usize) -> Self {
            Self
        }
        pub fn with_limits(_: usize, _: usize) -> Self {
            Self
        }
        pub fn with_soft_limit(_: usize) -> Self {
            Self
        }
        pub fn try_with_limits(
            soft_limit: usize,
            hard_limit: usize,
        ) -> Result<Self, crate::governor::MemoryConfigError> {
            crate::governor::MemoryConfig::with_limits(soft_limit, hard_limit).map(|_| Self)
        }
        pub fn validate(&self) -> Result<(), crate::governor::MemoryConfigError> {
            Ok(())
        }
    }
    impl Default for GcConfig {
        fn default() -> Self {
            Self::new()
        }
    }

    pub struct GcHeap;
    impl Default for GcHeap {
        fn default() -> Self {
            Self::new()
        }
    }
    impl GcHeap {
        pub const fn new() -> Self {
            Self
        }
        pub fn set_config(&self, _: Arc<GcConfig>) {}
        /// No-op counterpart of the GC build's env-driven configuration.
        /// Region allocation has no soft limit to configure, but the runtime
        /// builder calls this unconditionally, so the method must exist in
        /// both builds.
        pub fn set_config_from_env(&self) {}
        pub fn register_root_tracer(&self, _: impl Fn(&mut MarkVisitor) + 'static) {}
        pub fn trace_registered_roots(&self, _: &mut MarkVisitor) {}
        pub fn memory_in_use(&self) -> usize {
            0
        }
        pub fn count(&self) -> usize {
            0
        }
        pub fn total_allocated(&self) -> usize {
            0
        }
        pub fn total_freed(&self) -> usize {
            0
        }
        pub fn collect<F: FnOnce(&mut MarkVisitor)>(&self, _: F) {}
        pub fn collect_auto(&self) -> bool {
            false
        }
    }
    unsafe impl Sync for GcHeap {}
    pub static HEAP: GcHeap = GcHeap::new();

    pub struct MutatorGuard;
    impl Drop for MutatorGuard {
        fn drop(&mut self) {}
    }
    pub struct StwGuard;
    impl Drop for StwGuard {
        fn drop(&mut self) {}
    }
    pub struct GcParked;

    pub struct GcCancellationStub;
    impl GcCancellationStub {
        pub const fn new() -> Self {
            Self
        }
        pub fn in_progress(&self) -> bool {
            false
        }
    }
    pub static CONFIG_CANCELLATION: GcCancellationStub = GcCancellationStub::new();

    pub fn safepoint() {}
    pub fn gc_requested() -> bool {
        false
    }
    pub fn take_gc_request() -> bool {
        false
    }
    pub fn begin_stw() -> Option<StwGuard> {
        None
    }
    pub fn register_mutator() -> MutatorGuard {
        MutatorGuard
    }
    pub fn registered_threads() -> usize {
        0
    }
    pub fn request_gc() {}
    pub fn check_cancellation() -> Result<(), GcParked> {
        Ok(())
    }
    pub fn park_thread() {}
    pub fn unpark_thread() {}
    pub fn wait_for_threads_to_park() {}

    pub struct AllocRootGuard;
    impl AllocRootGuard {
        pub fn release(&self) {}
    }
    impl Drop for AllocRootGuard {
        fn drop(&mut self) {}
    }
    pub fn push_alloc_frame() -> AllocRootGuard {
        AllocRootGuard
    }
    pub fn retain_in_alloc_frame<T: crate::Trace>(_value: &T) {}
    pub fn alloc_root_mark() -> usize {
        0
    }
    /// Nothing is rooted without a collector, so every pointer counts as kept.
    pub fn release_alloc_roots_keeping<T: crate::Trace + 'static>(
        _mark: usize,
        _keep: &[*const T],
    ) -> u64 {
        u64::MAX
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod static_gc_ptr_tests {
    use super::StaticGcPtr;

    /// Positive control for the `compile_fail` doctests on `StaticGcPtr`:
    /// a `Sync` pointee keeps the pointer `Send + Sync` (issue #553).
    #[test]
    fn static_gc_ptr_is_send_sync_for_sync_pointee() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<StaticGcPtr<u8>>();
        assert_send_sync::<StaticGcPtr<String>>();
        assert_send_sync::<StaticGcPtr<std::sync::Mutex<u8>>>();
    }
}

#[cfg(all(test, not(feature = "no-gc")))]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Debug)]
    #[allow(dead_code)]
    struct Tracked {
        value: i32,
        dropped: Arc<Mutex<bool>>,
    }
    impl Drop for Tracked {
        fn drop(&mut self) {
            *self.dropped.lock().unwrap() = true;
        }
    }
    impl Trace for Tracked {
        fn trace(&self, _: &mut MarkVisitor) {}
    }

    #[derive(Debug)]
    #[allow(dead_code)]
    struct Parent {
        child: GcPtr<Tracked>,
    }
    impl Trace for Parent {
        fn trace(&self, visitor: &mut MarkVisitor) {
            visitor.visit(&self.child);
        }
    }

    fn fresh_heap() -> gc_full::GcHeap {
        let heap = gc_full::GcHeap::new();
        heap.set_config(Arc::new(GcConfig::with_limits(10000, 50000)));
        heap
    }

    #[test]
    fn alloc_and_get() {
        let heap = fresh_heap();
        let p = heap.alloc(42i64);
        assert_eq!(*p.get(), 42);
        assert_eq!(heap.count(), 1);
    }

    #[test]
    fn clone_is_same_ptr() {
        let heap = fresh_heap();
        let p = heap.alloc(99i64);
        let q = p.clone();
        assert!(GcPtr::ptr_eq(&p, &q));
    }

    #[test]
    fn parse_limit_mb_handles_valid_unset_and_malformed() {
        // Valid: converts megabytes to bytes.
        assert_eq!(gc_full::parse_limit_mb("X", Some("4"), 7), 4 * 1024 * 1024);
        // Surrounding whitespace is tolerated.
        assert_eq!(
            gc_full::parse_limit_mb("X", Some(" 4 "), 7),
            4 * 1024 * 1024
        );
        // Unset: falls back to the default.
        assert_eq!(gc_full::parse_limit_mb("X", None, 7), 7);
        // Malformed must NOT panic — it falls back to the default.
        assert_eq!(gc_full::parse_limit_mb("X", Some("foo"), 7), 7);
        assert_eq!(gc_full::parse_limit_mb("X", Some(""), 7), 7);
        assert_eq!(gc_full::parse_limit_mb("X", Some("-1"), 7), 7);
        // Absurdly large value saturates rather than overflowing.
        assert_eq!(
            gc_full::parse_limit_mb("X", Some(&usize::MAX.to_string()), 7),
            usize::MAX
        );
    }

    #[test]
    fn collect_keeps_reachable() {
        let heap = fresh_heap();
        let dropped = Arc::new(Mutex::new(false));
        let p = heap.alloc(Tracked {
            value: 2,
            dropped: dropped.clone(),
        });
        heap.collect(|vis| vis.visit(&p));
        assert_eq!(heap.count(), 1);
        assert!(!*dropped.lock().unwrap());
    }

    #[test]
    fn b1_two_isolates_independent_heaps() {
        use std::sync::{Arc, Barrier};
        // Each thread has its own ISOLATE_HEAP; allocations on one do not appear
        // in the other.
        let barrier = Arc::new(Barrier::new(2));
        let b1 = barrier.clone();
        let h1 = std::thread::Builder::new()
            .name("isolate-1".into())
            .spawn(move || {
                let _mutator = crate::register_mutator();
                // Allocate 100 objects on this isolate's heap
                let _ptrs: Vec<_> = (0_i64..100)
                    .map(|i| crate::gc_full::HEAP.alloc(i))
                    .collect();
                b1.wait(); // both threads are now at peak allocation
                // This isolate has exactly 100 live objects
                assert_eq!(
                    crate::gc_full::HEAP.count(),
                    100,
                    "isolate-1 heap count should be 100"
                );
            })
            .unwrap();

        let b2 = barrier.clone();
        let h2 = std::thread::Builder::new()
            .name("isolate-2".into())
            .spawn(move || {
                let _mutator = crate::register_mutator();
                // Allocate 200 objects on this isolate's heap
                let _ptrs: Vec<_> = (0_i64..200)
                    .map(|i| crate::gc_full::HEAP.alloc(i))
                    .collect();
                b2.wait();
                // This isolate has exactly 200 live objects, unaffected by isolate-1
                assert_eq!(
                    crate::gc_full::HEAP.count(),
                    200,
                    "isolate-2 heap count should be 200"
                );
            })
            .unwrap();

        h1.join().expect("isolate-1 panicked");
        h2.join().expect("isolate-2 panicked");
    }

    #[test]
    fn b1_two_isolates_gc_independently() {
        // Two threads run allocation-heavy loops and GC their own heaps independently.
        let h1 = std::thread::Builder::new()
            .name("gc-isolate-1".into())
            .spawn(|| {
                let _mutator = crate::register_mutator();
                let heap = &crate::gc_full::HEAP;
                heap.set_config(Arc::new(GcConfig::with_limits(16_384, 65_536)));
                // Allocate in batches and collect; each collection touches only this heap
                for _ in 0..5 {
                    let _ptrs: Vec<_> = (0_i64..50).map(|i| heap.alloc(i)).collect();
                    // drive a manual collect with no roots so objects are freed
                    heap.collect(|_| {});
                    heap.collect(|_| {}); // second pass clears grace-period objects
                }
                // After all collections the heap should be empty (or close to it).
                // We don't assert an exact count because alloc_frame roots may keep
                // some alive; just assert we can collect without panicking.
            })
            .unwrap();

        let h2 = std::thread::Builder::new()
            .name("gc-isolate-2".into())
            .spawn(|| {
                let _mutator = crate::register_mutator();
                let heap = &crate::gc_full::HEAP;
                heap.set_config(Arc::new(GcConfig::with_limits(16_384, 65_536)));
                for _ in 0..5 {
                    let _ptrs: Vec<_> = (0_i64..50).map(|i| heap.alloc(i)).collect();
                    heap.collect(|_| {});
                    heap.collect(|_| {});
                }
            })
            .unwrap();

        h1.join().expect("gc-isolate-1 panicked");
        h2.join().expect("gc-isolate-2 panicked");
    }
}

#[cfg(all(test, feature = "no-gc"))]
mod nogc_tests {
    use super::*;
    use alloc_ctx::{ScratchGuard, StaticCtxGuard};

    #[test]
    fn cached_parent_survives_a_child_mutation_into_another_scope() {
        struct Node {
            child: Option<GcPtr<Node>>,
            label: String,
        }
        impl Trace for Node {
            fn immutable_children(&self) -> bool {
                true
            }
            fn trace(&self, visitor: &mut MarkVisitor) {
                if let Some(child) = &self.child {
                    visitor.visit(child);
                }
            }
        }
        struct Root(GcPtr<Node>);
        impl Trace for Root {
            fn trace(&self, visitor: &mut MarkVisitor) {
                visitor.visit(&self.0);
            }
        }
        let (parent, lease) = {
            let _source = ScratchGuard::new();
            let mut child = GcPtr::new(Node {
                child: None,
                label: "middle".into(),
            });
            let parent = GcPtr::new(Node {
                child: Some(child.clone()),
                label: "parent".into(),
            });
            let lease = region::RegionLease::for_value(&Root(parent.clone()));
            {
                let _new_source = ScratchGuard::new();
                child.get_mut().child = Some(GcPtr::new(Node {
                    child: None,
                    label: "new".into(),
                }));
            }
            // This stops at the cached parent. The child's mutation guard must
            // have acquired the newly referenced region independently.
            let cached = region::RegionLease::for_value(&Root(parent.clone()));
            drop(lease);
            (parent, cached)
        };
        assert_eq!(
            parent
                .get()
                .child
                .as_ref()
                .unwrap()
                .get()
                .child
                .as_ref()
                .unwrap()
                .get()
                .label,
            "new"
        );
        drop(lease);
    }

    #[test]
    fn invocation_caches_follow_their_mutator_and_expire_before_reuse() {
        let first = alloc_ctx::InvocationGuard::new(4096);
        alloc_ctx::invocation_cache_insert("test", "same".into(), 1);
        let mut other = mutator::MutatorState::fresh();
        other.swap_with_current();
        {
            let _second = alloc_ctx::InvocationGuard::new(4096);
            assert!(alloc_ctx::invocation_cache_get("test", "same").is_none());
            alloc_ctx::invocation_cache_insert("test", "same".into(), 2);
        }
        other.swap_with_current();
        assert_eq!(alloc_ctx::invocation_cache_get("test", "same"), Some(1));
        drop(first);
        let _next = alloc_ctx::InvocationGuard::new(4096);
        assert!(alloc_ctx::invocation_cache_get("test", "same").is_none());
    }

    #[test]
    fn immutable_flags_do_not_grow_boxes_or_change_identity() {
        assert_eq!(std::mem::size_of::<GcBox<i64>>(), 16);
        let _source = ScratchGuard::new();
        let original = GcPtr::new(String::from("compact"));
        let copy = unsafe { original.clone_immutable() };
        assert!(copy.is_relocated_immutable());
        assert!(!original.is_relocated_immutable());
        assert!(GcPtr::identity_eq(&original, &copy));
    }

    #[test]
    fn alloc_in_static_context() {
        let _g = StaticCtxGuard::new();
        let p = GcPtr::new(42i64);
        assert_eq!(*p.get(), 42);
    }

    #[test]
    fn alloc_in_scratch_region() {
        let mut scratch = ScratchGuard::new();
        let p = GcPtr::new(99i64);
        assert_eq!(*p.get(), 99);
        scratch.pop_for_return();
        assert_eq!(*p.get(), 99);
        // scratch drops here, resets the region
    }

    #[test]
    fn ptr_eq() {
        let _g = StaticCtxGuard::new();
        let p = GcPtr::new(1i64);
        let q = p.clone();
        assert!(GcPtr::ptr_eq(&p, &q));
    }
}
