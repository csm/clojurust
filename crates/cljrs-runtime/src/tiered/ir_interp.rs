//! Tier 1 IR interpreter: executes [`IrFunction`] over a VarId→Value register file.
//!
//! This replaces tree-walking of `Form` ASTs with interpretation of the
//! ANF IR.  Benefits:
//! - Escape analysis results are available (region allocation)
//! - Same IR feeds both interpretation and JIT compilation
//! - Optimization passes (constant folding, etc.) apply uniformly
//!
//! The interpreter maintains a dense register file (`Vec<Option<Value>>`)
//! indexed by `VarId`.  Control flow follows the block graph via
//! `Terminator`s.

use std::sync::Arc;

use cljrs_gc::GcPtr;
use cljrs_ir::{
    BlockId, ClosureTemplate, Const, Inst, IrFunction, KnownFn, RegionAllocKind, Terminator, VarId,
};
use cljrs_value::value::{MapValue, SetValue};
use cljrs_value::{
    CljxCons, CljxFn, NativeFn, PersistentHashSet, PersistentList, PersistentVector, Value,
};

use crate::env::apply::apply_value;
use crate::env::env::{Env, GlobalEnv};
use crate::env::error::{EvalError, EvalResult, value_error_to_eval_error};
use crate::interp::destructure::value_to_seq_vec;
use crate::tiered::jit_state::{OsrPoll, OsrSlot};

// ── Register file ───────────────────────────────────────────────────────────

/// Dense register file indexed by `VarId`.
///
/// Uses `Box<[Option<Value>]>` rather than `Vec` so the heap address of the
/// slice data is stable after construction.  This lets us register the slice as
/// a GC root via `root_option_values` without worrying about reallocation
/// invalidating the stored raw pointer.
struct Registers {
    values: Box<[Option<Value>]>,
    /// Region handle that invalidated a register, when applicable.  Keeping
    /// this state separate from `values` lets malformed IR fail before it can
    /// dereference a pointer whose region has already been released.
    expired_in: Box<[Option<VarId>]>,
}

impl Registers {
    fn new(capacity: u32) -> Self {
        Self {
            values: vec![None; capacity as usize].into_boxed_slice(),
            expired_in: vec![None; capacity as usize].into_boxed_slice(),
        }
    }

    fn get(&self, id: VarId) -> &Value {
        let index = id.0 as usize;
        self.values[index].as_ref().unwrap_or_else(|| {
            if let Some(region) = self.expired_in[index] {
                panic!("IR interpreter: register {id} outlived region {region}");
            }
            panic!("IR interpreter: uninitialized register {id}");
        })
    }

    fn set(&mut self, id: VarId, val: Value) {
        // Bounds check: VarIds are allocated sequentially up to ir_func.next_var,
        // so any out-of-range access indicates malformed IR.
        let index = id.0 as usize;
        self.values[index] = Some(val);
        self.expired_in[index] = None;
    }

    fn expire(&mut self, id: VarId, region: VarId) {
        let index = id.0 as usize;
        self.values[index] = None;
        self.expired_in[index] = Some(region);
    }

    fn retire(&mut self, dead: &[VarId]) {
        for id in dead {
            self.values[id.0 as usize] = None;
        }
    }

    fn get_cloned(&self, id: VarId) -> Value {
        self.get(id).clone()
    }
}

// ── Region state ────────────────────────────────────────────────────────────

/// A region entry in the interpreter's local region stack.
struct RegionEntry {
    handle: VarId,
    allocations: Vec<VarId>,
    /// `Some` until closed; taken by `Drop`.  The region is also pushed onto
    /// the cljrs_gc thread-local REGION_STACK via `push_region_raw`.
    region: Option<Box<cljrs_gc::region::Region>>,
}

impl Drop for RegionEntry {
    fn drop(&mut self) {
        if let Some(region) = self.region.take() {
            // Pops the thread-local stack entry, then resets the region — or
            // retires it if a publish barrier poisoned it (Phase 10.5
            // heap-promotion fallback).
            cljrs_gc::region::close_region(region);
        }
    }
}

/// Per-execution region state: the owned scope stack plus the handle map
/// binding region `VarId`s to their concrete regions.
///
/// The handle map is what makes `RegionAlloc(dst, region, …)` allocate into
/// the *named* region rather than blindly into the innermost open scope —
/// essential once a region-parameterised callee opens scopes of its own: an
/// alloc naming the inherited `RegionParam` must go into the caller's region
/// even while an inner scope is on top of the stack.  (Compiled code gets the
/// same semantics by passing the `*mut Region` handle to `rt_region_alloc_*`.)
#[derive(Default)]
struct RegionFrame {
    stack: Vec<RegionEntry>,
    /// `region VarId → live region` for every `RegionStart`/`RegionParam` in
    /// this frame.  Functions have at most a handful of region vars.
    handles: Vec<(VarId, *mut cljrs_gc::region::Region)>,
    /// The caller's region, when this frame is a region-parameterised callee
    /// entered via `CallWithRegion`.
    inherited: Option<*mut cljrs_gc::region::Region>,
}

impl RegionFrame {
    fn bind(&mut self, var: VarId, region: *mut cljrs_gc::region::Region) {
        self.handles.push((var, region));
    }

    fn lookup(&self, var: VarId) -> Option<*mut cljrs_gc::region::Region> {
        self.handles
            .iter()
            .rev()
            .find(|(v, _)| *v == var)
            .map(|&(_, r)| r)
    }

    fn record_allocation(&mut self, region: VarId, dst: VarId) {
        if let Some(entry) = self
            .stack
            .iter_mut()
            .rev()
            .find(|entry| entry.handle == region)
        {
            entry.allocations.push(dst);
        }
    }

    fn close(&mut self, region: VarId) -> RegionEntry {
        let entry = self
            .stack
            .pop()
            .unwrap_or_else(|| panic!("IR interpreter: RegionEnd for unopened region {region}"));
        assert_eq!(
            entry.handle, region,
            "IR interpreter: RegionEnd closed {region} while {} was active",
            entry.handle
        );
        self.handles.retain(|(handle, _)| *handle != region);
        entry
    }
}

/// Allocate `val` into `target` when given, falling back to the innermost
/// thread-local region (then the GC heap).
fn region_alloc_val<T: cljrs_gc::Trace + 'static>(
    target: Option<*mut cljrs_gc::region::Region>,
    val: T,
) -> cljrs_gc::GcPtr<T> {
    #[cfg(feature = "no-gc")]
    {
        let _ = target;
        GcPtr::new(val)
    }
    #[cfg(not(feature = "no-gc"))]
    match target {
        // SAFETY: handles are only bound to regions owned by a live
        // `RegionEntry` of this or a caller's frame.
        Some(region) => unsafe { (*region).alloc(val) },
        None => {
            if cljrs_gc::region::region_is_active() {
                unsafe { cljrs_gc::region::try_alloc_in_region(val).unwrap() }
            } else {
                GcPtr::new(val)
            }
        }
    }
}

// ── OSR (on-stack replacement) bookkeeping ──────────────────────────────────

/// Per-execution OSR state — Phase 10.4.
///
/// Allocated lazily on the first loop back-edge of an OSR-eligible execution
/// (a top-level arity dispatched through `execute_ir`), so straight-line
/// functions pay nothing.  Back-edge counts are local to one execution on
/// purpose: a loop that is hot *within a single call* is exactly the case
/// invocation-count tiering cannot promote; loops spread over many short
/// calls are already covered by the invocation counter.
struct OsrLocal {
    arity_id: u64,
    threshold: u32,
    /// Back-edge count per loop header (`BlockId.0`).
    counts: std::collections::HashMap<u32, u32>,
    /// Header we are waiting on: compilation requested (or already published),
    /// checked at each loop-header entry.
    polling: Option<BlockId>,
    /// Headers that must not be polled or re-requested in this execution
    /// (compilation failed, or a transfer was declined).
    dead: std::collections::HashSet<u32>,
}

/// Record one loop back-edge to `target`.  Crossing the threshold requests OSR
/// compilation (idempotent across executions via the global table).
fn record_back_edge(
    osr: &mut Option<Box<OsrLocal>>,
    arity_id: u64,
    target: BlockId,
    ir_func: &IrFunction,
    globals: &GlobalEnv,
) {
    let ol = osr.get_or_insert_with(|| {
        Box::new(OsrLocal {
            arity_id,
            threshold: crate::tiered::jit_state::osr_threshold().max(1),
            counts: std::collections::HashMap::new(),
            polling: None,
            dead: std::collections::HashSet::new(),
        })
    });
    if ol.polling == Some(target) || ol.dead.contains(&target.0) {
        return;
    }
    let count = {
        let c = ol.counts.entry(target.0).or_insert(0);
        *c += 1;
        *c
    };
    if count == 1 {
        // A previous execution may already have requested (or finished)
        // compilation of this loop — start polling right away.
        match globals.jit().osr_poll(arity_id, target.0) {
            OsrPoll::Ready(_) | OsrPoll::Pending => {
                ol.polling = Some(target);
                return;
            }
            OsrPoll::Failed => {
                ol.dead.insert(target.0);
                return;
            }
            OsrPoll::NotRequested => {}
        }
    }
    if count >= ol.threshold {
        globals.jit().osr_request(arity_id, target.0, ir_func);
        ol.polling = Some(target);
    }
}

/// Transfer this execution into compiled OSR-entry code: snapshot the live-in
/// registers, call the native entry, and hand back its result as the result of
/// the whole call.
///
/// Returns `None` (caller keeps interpreting) if any live-in register is not
/// yet initialized — a conservatively declined transfer, not an error.
fn try_osr_enter(slot: &OsrSlot, regs: &Registers, env: &mut Env) -> Option<EvalResult> {
    let mut call_args: Vec<Value> = Vec::with_capacity(slot.live_ins.len());
    for var in slot.live_ins.iter() {
        let v = regs.values.get(var.0 as usize).and_then(|v| v.as_ref())?;
        call_args.push(v.clone());
    }
    tracing::debug!(
        target: "jit",
        "osr entering native code ({} live-ins, epoch={})",
        call_args.len(),
        slot.epoch
    );

    // Same protocol as `call_jit_native` (apply.rs): keep the backing module
    // alive for the duration of the frame, root the caller env and the
    // snapshot, and track allocations made inside the native frame.
    let _jit_frame = crate::tiered::jit_state::push_jit_frame(slot.epoch);
    let _caller_root = crate::env::gc_roots::push_env_root(env);
    let _arg_roots = crate::env::gc_roots::root_values(&call_args);
    let _alloc_frame = cljrs_gc::push_alloc_frame();

    let arg_ptrs: Vec<*const Value> = call_args.iter().map(|v| v as *const Value).collect();
    // SAFETY: fn_ptr was produced by Cranelift JIT with the C ABI and exactly
    // `live_ins.len()` `*const Value` params (`build_osr_function` caps this at
    // the dispatch limit); all arg pointers are live for the call.
    let result_ptr = unsafe { crate::tiered::jit_state::dispatch_jit_call(slot.fn_ptr, &arg_ptrs) };
    // SAFETY: result_ptr points to a live Value in ALLOC_ROOTS; clone it
    // before the alloc frame drops.
    let result = unsafe { (*result_ptr).clone() };

    // Same as `call_jit_native`: an uncaught `(throw …)` inside native code
    // stashes the thrown value and returns the nil sentinel — surface it as an
    // error while the alloc frame still roots it.
    let pending_exception = env.globals.jit().take_pending_exception();
    let resource_error = env.globals.jit().take_pending_resource_error();
    if let Some(error) = resource_error {
        return Some(Err(crate::env::error::value_error_to_eval_error(error)));
    }
    if let Err(fault) = crate::env::gc_roots::check_memory_fault() {
        return Some(Err(fault));
    }
    if let Some(thrown) = pending_exception {
        return Some(Err(crate::env::error::EvalError::Thrown(thrown)));
    }
    Some(Ok(result))
}

// ── Public entry point ──────────────────────────────────────────────────────

/// Execute an IR function with the given arguments.
///
/// This is the Tier 1 execution path, called from `call_cljrs_fn` when
/// a cached `IrFunction` is available.
///
/// # Arguments
/// * `ir_func` — the IR function to execute
/// * `args` — argument values (positional, already matched to the arity)
/// * `globals` — the shared global environment
/// * `ns` — the namespace context for global lookups
/// * `env` — caller's Env (for calling back into `apply_value`)
pub fn interpret_ir(
    ir_func: &IrFunction,
    args: Vec<Value>,
    globals: &Arc<GlobalEnv>,
    ns: &Arc<str>,
    env: &mut Env,
) -> EvalResult {
    interpret_ir_with_liveness(ir_func, args, globals, ns, env, None, None)
}

/// Like [`interpret_ir`], with OSR enabled when `osr_arity_id` is given.
///
/// `osr_arity_id` is the `ir_arity_id` under which loop back-edges are counted
/// and OSR-compiled entries are published.  Pass `None` (or use
/// [`interpret_ir`]) for executions that have no stable arity identity, e.g.
/// IR closures and region-parameterised subfunction calls.
pub fn interpret_ir_with_osr(
    ir_func: &IrFunction,
    args: Vec<Value>,
    globals: &Arc<GlobalEnv>,
    ns: &Arc<str>,
    env: &mut Env,
    osr_arity_id: Option<u64>,
) -> EvalResult {
    interpret_ir_inner(ir_func, args, globals, ns, env, osr_arity_id, None, None)
}

/// Execute IR with exact snapshot liveness metadata.
///
/// The metadata is advisory: rejected or absent analysis retains the
/// conservative whole-register-root behavior.
pub(crate) fn interpret_ir_with_liveness(
    ir_func: &IrFunction,
    args: Vec<Value>,
    globals: &Arc<GlobalEnv>,
    ns: &Arc<str>,
    env: &mut Env,
    osr_arity_id: Option<u64>,
    liveness: Option<Arc<cljrs_ir::liveness::Liveness>>,
) -> EvalResult {
    interpret_ir_inner(
        ir_func,
        args,
        globals,
        ns,
        env,
        osr_arity_id,
        None,
        liveness,
    )
}

#[allow(clippy::too_many_arguments)]
fn interpret_ir_inner(
    ir_func: &IrFunction,
    args: Vec<Value>,
    globals: &Arc<GlobalEnv>,
    ns: &Arc<str>,
    env: &mut Env,
    osr_arity_id: Option<u64>,
    inherited_region: Option<*mut cljrs_gc::region::Region>,
    liveness: Option<Arc<cljrs_ir::liveness::Liveness>>,
) -> EvalResult {
    cljrs_value::realization::catch_value(|| {
        interpret_ir_body(
            ir_func,
            args,
            globals,
            ns,
            env,
            osr_arity_id,
            inherited_region,
            liveness.as_deref(),
        )
    })
    .unwrap_or_else(|message| Err(value_error_to_eval_error(message)))
}

#[allow(clippy::too_many_arguments)]
fn interpret_ir_body(
    ir_func: &IrFunction,
    args: Vec<Value>,
    globals: &Arc<GlobalEnv>,
    ns: &Arc<str>,
    env: &mut Env,
    osr_arity_id: Option<u64>,
    inherited_region: Option<*mut cljrs_gc::region::Region>,
    liveness: Option<&cljrs_ir::liveness::Liveness>,
) -> EvalResult {
    // GC safepoint at function entry.  Root the arguments first: a caller
    // such as a native `reduce` may hold the only reference to them.
    {
        let _args_root = crate::env::gc_roots::root_values(&args);
        crate::env::gc_roots::gc_safepoint(env)?;
    }

    let mut regs = Registers::new(ir_func.next_var);
    // Keep all values in the register file alive across GC safepoints.
    // The Box<[Option<Value>]> slice address is stable; this guard pops the
    // root entry when interpret_ir returns (or unwinds).
    let _regs_root = crate::env::gc_roots::root_option_values(&regs.values);
    let mut region_frame = RegionFrame {
        inherited: inherited_region,
        ..RegionFrame::default()
    };

    // Bind parameters to registers.
    for (i, (_name, var_id)) in ir_func.params.iter().enumerate() {
        if i < args.len() {
            regs.set(*var_id, args[i].clone());
        } else {
            regs.set(*var_id, Value::Nil);
        }
    }

    // The rooted register file now owns each parameter value. Bindings whose
    // names cannot be read by this function or its region subfunctions are
    // redundant roots; clear them immediately, even in a single long block.
    // Without whole-function liveness there is no proof, so retain them.
    if let Some(live) = liveness {
        for &i in &live.retirable_params {
            env.retire_binding(&ir_func.params[i].0);
        }
    }

    // Mark where this call's heap allocations start in ALLOC_ROOTS.  Each loop
    // back-edge releases them (see `RecurJump` below).  The frame is never
    // dropped: on return the allocations made since the last back-edge,
    // including the result, stay rooted in the caller's frame as they did
    // before IR calls had a frame, since native callers rely on that.
    let alloc_frame = std::mem::ManuallyDrop::new(cljrs_gc::push_alloc_frame());

    // Build a block index for O(1) lookup.
    // In the common case (dense sequential IDs), this is None and we use
    // block_id.0 directly as the index — no allocation at all.
    let block_index = ir_func.block_index();

    // Closure to resolve BlockId → index in ir_func.blocks.
    let resolve = |bid: &BlockId| -> usize {
        match &block_index {
            Some(table) => table[bid.0 as usize],
            None => bid.0 as usize,
        }
    };

    let mut first_entry = true;

    // Start at block 0.
    let mut current_block_idx: usize = 0;
    let mut prev_block_id = BlockId(u32::MAX); // sentinel

    // Lazily allocated OSR back-edge state (only for OSR-eligible executions
    // that actually take a loop back-edge).
    let mut osr: Option<Box<OsrLocal>> = None;

    loop {
        let block = &ir_func.blocks[current_block_idx];

        // Charge one weighted checkpoint per basic block.  Using the number
        // of IR operations keeps Tier 1 and generated native code on the same
        // approximate scale without putting a branch around every operation.
        let block_cost = (block.phis.len() + block.insts.len() + 1) as u64;
        if !crate::env::gas::charge(block_cost) {
            return Err(EvalError::GasExhausted);
        }

        // Resolve phi nodes based on predecessor.  Phis are a parallel copy:
        // read every incoming value before writing any destination, or a
        // `(recur b a)` that swaps loop locals would see the first phi's new
        // value in the second (issue #477).
        if !block.phis.is_empty() {
            let mut incoming: Vec<(VarId, Value)> = Vec::with_capacity(block.phis.len());
            for phi in &block.phis {
                if let Inst::Phi(dst, entries) = phi
                    && let Some((_, var_id)) =
                        entries.iter().find(|(from, _)| *from == prev_block_id)
                {
                    incoming.push((*dst, regs.get_cloned(*var_id)));
                }
            }
            for (dst, value) in incoming {
                regs.set(dst, value);
            }
        }

        // OSR transfer: once a hot loop header's compilation has been
        // requested, check for published native code each time we re-enter the
        // header (i.e. after its phis — the loop variables — are resolved).
        if let Some(ol) = osr.as_deref_mut()
            && ol.polling == Some(block.id)
        {
            match globals.jit().osr_poll(ol.arity_id, block.id.0) {
                OsrPoll::Ready(slot) => {
                    // Regions opened before the loop stay open across the
                    // transfer (the OSR variant drops their RegionEnds) and
                    // are closed as usual when `region_stack` unwinds after
                    // the native call returns.
                    if let Some(result) = try_osr_enter(&slot, &regs, env) {
                        return result;
                    }
                    ol.polling = None;
                    ol.dead.insert(block.id.0);
                }
                OsrPoll::Failed => {
                    ol.polling = None;
                    ol.dead.insert(block.id.0);
                }
                _ => {}
            }
        }

        // OSR reads the header phis before cleanup. Retire the first-entry
        // registers and predecessor-specific phi operands only after the
        // transfer attempt.
        if let Some(liveness) = liveness
            && let Some(block_live) = liveness.blocks.get(&block.id)
        {
            if first_entry {
                for (_, var) in &ir_func.params {
                    if !block_live.live_in.contains(*var) {
                        regs.retire(&[*var]);
                    }
                }
            } else if let Some(dead) = liveness.after_phis.get(&(prev_block_id, block.id)) {
                regs.retire(dead);
            }
            regs.retire(&block_live.dead_phis);
        }
        first_entry = false;

        // Execute instructions.
        for (index, inst) in block.insts.iter().enumerate() {
            execute_inst(
                inst,
                &mut regs,
                &mut region_frame,
                ir_func,
                globals,
                ns,
                env,
            )?;
            if let Some(liveness) = liveness
                && let Some(block_liveness) = liveness.blocks.get(&block.id)
                && let Some(dead) = block_liveness.after_inst.get(index)
            {
                regs.retire(dead);
            }
        }

        // Execute terminator.
        match &block.terminator {
            Terminator::Return(var_id) => {
                return Ok(regs.get_cloned(*var_id));
            }
            Terminator::Jump(target) => {
                if let Some(liveness) = liveness
                    && let Some(edge) = liveness.edges.get(&(block.id, *target))
                {
                    regs.retire(edge);
                }
                prev_block_id = block.id;
                current_block_idx = resolve(target);
            }
            Terminator::Branch {
                cond,
                then_block,
                else_block,
            } => {
                prev_block_id = block.id;
                let cond_val = regs.get(*cond);
                let truthy = is_truthy(cond_val);
                let target = if truthy { then_block } else { else_block };
                if let Some(liveness) = liveness
                    && let Some(edge) = liveness.edges.get(&(block.id, *target))
                {
                    regs.retire(edge);
                }
                current_block_idx = resolve(target);
            }
            Terminator::RecurJump { target, args: _ } => {
                // Every value live across the back-edge is in the register
                // file, which is rooted for the whole call, so the previous
                // iterations' allocations need no alloc-frame roots: release
                // them so the dead intermediates are collectable.
                if let Some(liveness) = liveness
                    && let Some(edge) = liveness.edges.get(&(block.id, *target))
                {
                    regs.retire(edge);
                }
                alloc_frame.release();

                // GC safepoint at loop back-edge.
                crate::env::gc_roots::gc_safepoint(env)?;

                // Loop back-edge counter: a hot header triggers background OSR
                // compilation; the transfer happens at the header entry above.
                if let Some(arity_id) = osr_arity_id {
                    record_back_edge(&mut osr, arity_id, *target, ir_func, globals);
                }

                // Jump to the target (loop header) block.
                // Phi nodes at the target block entry will resolve the new
                // loop variable values based on this block as predecessor.
                prev_block_id = block.id;
                current_block_idx = resolve(target);
            }
            Terminator::Unreachable => {
                return Err(EvalError::Runtime(
                    "IR interpreter: reached unreachable".to_string(),
                ));
            }
        }
    }
}

// ── Truthiness ──────────────────────────────────────────────────────────────

/// Clojure truthiness: everything is truthy except `nil` and `false`.
fn is_truthy(val: &Value) -> bool {
    !matches!(val, Value::Nil | Value::Bool(false))
}

// ── Instruction execution ───────────────────────────────────────────────────

fn execute_inst(
    inst: &Inst,
    regs: &mut Registers,
    regions: &mut RegionFrame,
    ir_func: &IrFunction,
    globals: &Arc<GlobalEnv>,
    ns: &Arc<str>,
    env: &mut Env,
) -> EvalResult<()> {
    match inst {
        Inst::Const(dst, c) => {
            regs.set(*dst, const_to_value(c)?);
        }

        Inst::LoadLocal(dst, name) => {
            // Look up in the caller's environment (captures, locals).
            let val = env
                .lookup(name)
                .ok_or_else(|| {
                    EvalError::Runtime(format!("IR interpreter: unbound local '{name}'"))
                })?
                .clone();
            regs.set(*dst, val);
        }

        Inst::LoadGlobal(dst, gns, name) => {
            let val = load_global_value(globals, gns, name, ns)?;
            regs.set(*dst, val);
        }

        Inst::LoadVar(dst, gns, name) => {
            let resolved_ns = globals.resolve_ns_part_in(ns, gns);
            let var = globals
                .lookup_var_in_ns(&resolved_ns, name)
                .ok_or_else(|| {
                    EvalError::Runtime(format!(
                        "IR interpreter: var not found {resolved_ns}/{name}"
                    ))
                })?;
            regs.set(*dst, Value::Var(var));
        }

        Inst::AllocVector(dst, elems) => {
            let items: Vec<Value> = elems.iter().map(|v| regs.get_cloned(*v)).collect();
            let pv = PersistentVector::from_iter(items);
            regs.set(*dst, Value::Vector(GcPtr::new(pv)));
        }

        Inst::AllocMap(dst, pairs) => {
            let kv: Vec<(Value, Value)> = pairs
                .iter()
                .map(|(k, v)| (regs.get_cloned(*k), regs.get_cloned(*v)))
                .collect();
            regs.set(*dst, Value::Map(MapValue::from_pairs(kv)));
        }

        Inst::AllocSet(dst, elems) => {
            let items: Vec<Value> = elems.iter().map(|v| regs.get_cloned(*v)).collect();
            let set = PersistentHashSet::from_iter(items);
            regs.set(*dst, Value::Set(SetValue::Hash(GcPtr::new(set))));
        }

        Inst::AllocList(dst, elems) => {
            let items: Vec<Value> = elems.iter().map(|v| regs.get_cloned(*v)).collect();
            regs.set(
                *dst,
                Value::List(GcPtr::new(PersistentList::from_iter(items))),
            );
        }

        Inst::AllocCons(dst, head, tail) => {
            let h = regs.get_cloned(*head);
            let t = regs.get_cloned(*tail);
            regs.set(*dst, Value::Cons(GcPtr::new(CljxCons { head: h, tail: t })));
        }

        Inst::AllocClosure(dst, template, captures) => {
            let val = alloc_closure(template, captures, regs, ir_func, globals, ns)?;
            regs.set(*dst, val);
        }

        Inst::CallKnown(dst, known_fn, args) => {
            // GC safepoint before call.
            crate::env::gc_roots::gc_safepoint(env)?;
            let arg_vals: Vec<Value> = args.iter().map(|v| regs.get_cloned(*v)).collect();
            let result = dispatch_known_fn(known_fn, arg_vals, env)?;
            regs.set(*dst, result);
        }

        Inst::Call(dst, callee, args) => {
            crate::env::gc_roots::gc_safepoint(env)?;
            let callee_val = regs.get_cloned(*callee);
            let arg_vals: Vec<Value> = args.iter().map(|v| regs.get_cloned(*v)).collect();
            let result = dispatch_or_sentinel(callee_val, arg_vals, globals, ns, env)?;
            regs.set(*dst, result);
        }

        Inst::CallDirect(dst, name, args) => {
            crate::env::gc_roots::gc_safepoint(env)?;
            let arg_vals: Vec<Value> = args.iter().map(|v| regs.get_cloned(*v)).collect();
            let result = dispatch_sentinel_by_name(name, arg_vals, globals, ns, env)?;
            regs.set(*dst, result);
        }

        Inst::Deref(dst, src) => {
            let val = regs.get_cloned(*src);
            let derefed = crate::interp::eval::deref_value(val)?;
            regs.set(*dst, derefed);
        }

        Inst::DefVar(dst, def_ns, name, val_var) => {
            // Always create a fresh, call-local Var (not registered in globals).
            // The ANF compiler uses DefVar as a mutable cell for letfn / named-fn
            // self-recursion; the cell is accessed only via the register returned
            // here, never via LoadGlobal, so name collisions with real globals are
            // harmless and we never need to touch the global namespace.
            let val = regs.get_cloned(*val_var);
            let fresh = cljrs_value::Var::new(def_ns.clone(), name.clone());
            fresh.bind(val);
            regs.set(*dst, Value::Var(GcPtr::new(fresh)));
        }

        Inst::SetBang(var_id, val_id) => {
            let var_val = regs.get(*var_id);
            let new_val = regs.get_cloned(*val_id);
            if let Value::Var(var) = var_val {
                // Try dynamic binding first, then root.
                if !crate::env::dynamics::set_thread_local(var, new_val.clone()) {
                    var.get().bind(new_val);
                }
            } else {
                return Err(EvalError::Runtime("set! target is not a Var".to_string()));
            }
        }

        Inst::Throw(val_id) => {
            let val = regs.get_cloned(*val_id);
            return Err(EvalError::Thrown(val));
        }

        Inst::Phi(..) => {
            // Phis are resolved at block entry, not here.
        }

        Inst::Recur(args) => {
            let vals: Vec<Value> = args.iter().map(|v| regs.get_cloned(*v)).collect();
            return Err(EvalError::Recur(vals));
        }

        Inst::SourceLoc(_span) => {
            // No-op — could update a "current span" for error reporting.
        }

        // ── Region allocation ───────────────────────────────────────────
        Inst::RegionStart(dst) => {
            let mut region = Box::new(cljrs_gc::region::Region::new());
            let region_ptr: *mut cljrs_gc::region::Region = &mut *region;
            unsafe { cljrs_gc::region::push_region_raw(region_ptr) };
            regions.stack.push(RegionEntry {
                handle: *dst,
                allocations: Vec::new(),
                region: Some(region),
            });
            regions.bind(*dst, region_ptr);
            regs.set(*dst, Value::Nil);
        }

        Inst::RegionAlloc(dst, region, kind, operands) => {
            let val = alloc_in_region(*kind, operands, regs, regions.lookup(*region))?;
            regions.record_allocation(*region, *dst);
            regs.set(*dst, val);
        }

        Inst::RegionEnd(region) => {
            // Invalidate direct results before dropping the backing region.
            // This makes malformed IR fail deterministically at the next use
            // instead of relying on allocator-specific freed-memory contents.
            let entry = regions.close(*region);
            for &allocation in &entry.allocations {
                regs.expire(allocation, *region);
            }
            drop(entry);
        }

        Inst::RegionParam(dst) => {
            // Bind the caller's region (threaded through `CallWithRegion`) so
            // `RegionAlloc`s naming this handle allocate into it even when
            // this frame opens scopes of its own.  The register itself holds
            // nil — region handles are not first-class values here.
            if let Some(region) = regions.inherited {
                regions.bind(*dst, region);
            }
            regs.set(*dst, Value::Nil);
        }

        Inst::CallWithRegion(dst, name, args, region) => {
            crate::env::gc_roots::gc_safepoint(env)?;
            let target = ir_func
                .subfunctions
                .iter()
                .find(|sf| sf.name.as_deref() == Some(name.as_ref()))
                .ok_or_else(|| {
                    EvalError::Runtime(format!(
                        "IR interpreter: CallWithRegion target {name} not found in subfunctions"
                    ))
                })?;
            let arg_vals: Vec<Value> = args.iter().map(|v| regs.get_cloned(*v)).collect();
            // Thread our region handle into the callee so its inherited
            // `RegionParam` allocations land in *this* region — by name, not
            // by stack position (the callee may open scopes of its own).
            let result = interpret_ir_inner(
                target,
                arg_vals,
                globals,
                ns,
                env,
                None,
                regions.lookup(*region),
                None,
            )?;
            regions.record_allocation(*region, *dst);
            regs.set(*dst, result);
        }

        // ── Async instructions ───────────────────────────────────────────
        //
        // Async IR functions are routed to tree-walking eval_async (via the
        // `try_ir_path` bypass in apply.rs), so these arms are rarely reached
        // in practice.  They provide a graceful sync-context fallback for the
        // cases where they are reached (e.g. in tests or non-async callers).
        Inst::Await { src, dst } => {
            // Same as the tree-walker's `await`: park (or block outside a
            // fiber) until the future, promise, or channel delivers.
            let val = regs.get_cloned(*src);
            let resolved = crate::interp::eval::await_value_sync(val, globals)?;
            regs.set(*dst, resolved);
        }

        Inst::Spawn { fn_reg, args, dst } => {
            // Dispatch through the async runtime hook if available; otherwise error.
            let callee = regs.get_cloned(*fn_reg);
            let arg_vals: Vec<Value> = args.iter().map(|v| regs.get_cloned(*v)).collect();
            let result = if let Some(rt) = globals.async_runtime() {
                // Build a minimal env carrying globals; run_async_fn will construct
                // the closure env from the callee's captured bindings.
                let spawn_env = Env::new(globals.clone(), ns);
                rt.spawn_async_call(callee, arg_vals, spawn_env)
            } else {
                return Err(EvalError::Runtime(
                    "IR interpreter: Spawn instruction requires async runtime (cljrs-async)".into(),
                ));
            };
            regs.set(*dst, result);
        }

        Inst::ChanTake { chan, dst } => {
            let chan_val = regs.get_cloned(*chan);
            let result = if let Some(rt) = globals.async_runtime() {
                rt.chan_take_blocking(chan_val)?
            } else {
                return Err(EvalError::Runtime(
                    "IR interpreter: ChanTake requires async runtime (cljrs-async)".into(),
                ));
            };
            regs.set(*dst, result);
        }

        Inst::ChanPut { chan, val } => {
            let chan_val = regs.get_cloned(*chan);
            let put_val = regs.get_cloned(*val);
            if let Some(rt) = globals.async_runtime() {
                rt.chan_put_blocking(chan_val, put_val)?;
            } else {
                return Err(EvalError::Runtime(
                    "IR interpreter: ChanPut requires async runtime (cljrs-async)".into(),
                ));
            }
        }

        // State-machine instructions only ever appear in a compiled poll
        // function (`is_async_poll_fn`); the Tier-1 interpreter never runs one
        // (async arities are dispatched through `eval_async` or the compiled
        // state machine, never lowered to a poll-fn for interpretation).
        Inst::StateStore { .. }
        | Inst::StateLoad { .. }
        | Inst::AsyncSuspend { .. }
        | Inst::AsyncResume { .. } => {
            return Err(EvalError::Runtime(
                "IR interpreter: async state-machine instructions are compile-only".into(),
            ));
        }
    }

    Ok(())
}

// ── Constant conversion ─────────────────────────────────────────────────────

fn const_to_value(c: &Const) -> EvalResult {
    Ok(match c {
        Const::Nil => Value::Nil,
        Const::Bool(b) => Value::Bool(*b),
        Const::Long(n) => Value::Long(*n),
        Const::Double(d) => Value::Double(*d),
        Const::Str(s) => Value::Str(GcPtr::new(s.to_string())),
        Const::Regex(s) => return crate::builtins::parse_regex(s),
        Const::Ratio(s) => return crate::builtins::parse_ratio(s),
        Const::BigDecimal(s) => return crate::builtins::parse_bigdecimal(s),
        Const::Keyword(k) => Value::Keyword(GcPtr::new(cljrs_value::keyword::Keyword::parse(k))),
        Const::Symbol(s) => Value::symbol(cljrs_value::Symbol::simple(s.clone())),
        Const::Char(c) => Value::Char(*c),
    })
}

// ── Global value lookup ─────────────────────────────────────────────────────

fn load_global_value(
    globals: &Arc<GlobalEnv>,
    ns: &str,
    name: &str,
    defining_ns: &str,
) -> EvalResult {
    // Versioned reference (`name@hash`): resolve through the shared service,
    // which lazily loads the immutable `ns@hash` namespace and looks up the
    // base name in it (with the native HEAD fallback).
    #[cfg(not(target_arch = "wasm32"))]
    if let (base_name, Some(commit)) = cljrs_value::symbol::split_version(name) {
        return crate::env::versioned::resolve_versioned_value(
            globals,
            defining_ns,
            Some(ns),
            base_name,
            commit,
        );
    }

    // Relative to the defining namespace, whose alias table a lowered
    // function's qualified names were written against.
    let resolved_ns = globals.resolve_ns_part_in(defining_ns, ns);

    if let Some(var) = globals.lookup_var_in_ns(&resolved_ns, name) {
        if let Some(val) = crate::env::dynamics::deref_var(&var) {
            return Ok(val);
        }
        return Err(EvalError::Runtime(format!(
            "IR interpreter: unbound var {resolved_ns}/{name}"
        )));
    }

    // Reference into a versioned namespace (`lib@hash`/name) that has not
    // been loaded this session: load it lazily and retry the lookup.
    #[cfg(not(target_arch = "wasm32"))]
    if let (base, Some(commit)) = cljrs_value::symbol::split_version(&resolved_ns)
        && !globals.is_loaded(&resolved_ns)
    {
        crate::env::versioned::ensure_versioned_ns_loaded(globals, base, commit)?;
        if let Some(var) = globals.lookup_var_in_ns(&resolved_ns, name)
            && let Some(val) = crate::env::dynamics::deref_var(&var)
        {
            return Ok(val);
        }
    }

    // Slash-named builtins (`Math/abs`, `Math/PI`, …) are registered in
    // clojure.core under their full `Class/member` name; the lowerer's
    // split_sym split them into (ns="Math", name="abs").  Mirror
    // eval_symbol's whole-symbol lookup (which reaches clojure.core through
    // the namespace's refers) before giving up.
    if let Some(val) = globals.lookup_in_ns(defining_ns, &format!("{ns}/{name}")) {
        return Ok(val);
    }

    // JVM class names resolve to themselves as symbols, mirroring eval_symbol.
    if crate::interp::eval::is_jvm_class_name(name) {
        return Ok(Value::symbol(cljrs_value::Symbol::simple(name)));
    }
    Err(EvalError::Runtime(format!(
        "IR interpreter: var not found {resolved_ns}/{name}"
    )))
}

// ── Region-aware allocation ─────────────────────────────────────────────────

fn alloc_in_region(
    kind: RegionAllocKind,
    operands: &[VarId],
    regs: &Registers,
    target: Option<*mut cljrs_gc::region::Region>,
) -> EvalResult {
    match kind {
        RegionAllocKind::Vector => {
            let items: Vec<Value> = operands.iter().map(|v| regs.get_cloned(*v)).collect();
            let pv = PersistentVector::from_iter(items);
            Ok(Value::Vector(region_alloc_val(target, pv)))
        }
        RegionAllocKind::Map => {
            // Operands are flattened [k, v, k, v, ...].
            let kv: Vec<(Value, Value)> = operands
                .chunks(2)
                .map(|pair| (regs.get_cloned(pair[0]), regs.get_cloned(pair[1])))
                .collect();
            Ok(Value::Map(MapValue::from_pairs(kv)))
        }
        RegionAllocKind::Set => {
            let items: Vec<Value> = operands.iter().map(|v| regs.get_cloned(*v)).collect();
            let set = PersistentHashSet::from_iter(items);
            Ok(Value::Set(SetValue::Hash(GcPtr::new(set))))
        }
        RegionAllocKind::List => {
            let items: Vec<Value> = operands.iter().map(|v| regs.get_cloned(*v)).collect();
            let list = PersistentList::from_iter(items);
            Ok(Value::List(region_alloc_val(target, list)))
        }
        RegionAllocKind::Cons => {
            if operands.len() == 2 {
                let h = regs.get_cloned(operands[0]);
                let t = regs.get_cloned(operands[1]);
                let cons = CljxCons { head: h, tail: t };
                Ok(Value::Cons(region_alloc_val(target, cons)))
            } else {
                Ok(Value::Nil)
            }
        }
    }
}

// ── Closure construction ────────────────────────────────────────────────────

fn alloc_closure(
    template: &ClosureTemplate,
    capture_vars: &[VarId],
    regs: &Registers,
    ir_func: &IrFunction,
    globals: &Arc<GlobalEnv>,
    ns: &Arc<str>,
) -> EvalResult {
    let captured_values: Arc<[Value]> = capture_vars.iter().map(|v| regs.get_cloned(*v)).collect();

    // Build a CljxFn-like wrapper using NativeFunction.
    // Each arity maps to a named subfunction in ir_func.subfunctions.
    // We use arity_fn_names (when present) to match each arity slot to its
    // correct subfunction by name, rather than relying on positional indexing.
    // Positional indexing is wrong when the parent function has more
    // subfunctions than arities (e.g. fnil has two inner lambdas but the
    // returned closure is only the second one).
    let subfuncs: Vec<Arc<IrFunction>> = if !template.arity_fn_names.is_empty() {
        template
            .arity_fn_names
            .iter()
            .map(|fn_name| {
                let sf = ir_func
                    .subfunctions
                    .iter()
                    .find(|sf| sf.name.as_deref() == Some(fn_name.as_ref()))
                    .unwrap_or_else(|| {
                        ir_func.subfunctions.first().unwrap_or_else(|| {
                            panic!("IR closure: no subfunctions for '{fn_name}'")
                        })
                    });
                Arc::new(clone_ir_function(sf))
            })
            .collect()
    } else {
        ir_func
            .subfunctions
            .iter()
            .map(clone_ir_function)
            .map(Arc::new)
            .collect()
    };

    let param_counts = template.param_counts.clone();
    let is_variadic = template.is_variadic.clone();
    let fn_name = template.name.clone();
    let closure_ns = ns.clone();
    let closure_globals = globals.clone();

    // Create a native function that dispatches to the IR interpreter.
    let nf = NativeFn {
        blocking_func: None,
        consuming_func: None,
        diagnostic_id: Default::default(),
        captures: captured_values.clone(),
        name: fn_name.as_deref().unwrap_or("<ir-closure>").into(),
        arity: if param_counts.len() == 1 && !is_variadic[0] {
            cljrs_value::Arity::Fixed(param_counts[0])
        } else {
            cljrs_value::Arity::Variadic {
                min: param_counts.iter().copied().min().unwrap_or(0),
            }
        },
        func: Arc::new({
            let captured_values = captured_values.clone();
            let subfuncs = subfuncs.clone();
            let param_counts = param_counts.clone();
            let is_variadic = is_variadic.clone();
            let closure_globals = closure_globals.clone();
            let closure_ns = closure_ns.clone();
            move |call_args: &[Value]| {
                // Select the right arity.
                let nargs = call_args.len();
                let mut best_idx = None;
                for (i, &pc) in param_counts.iter().enumerate() {
                    if is_variadic[i] && nargs >= pc {
                        // Variadic: accept pc or more.
                        match best_idx {
                            None => best_idx = Some(i),
                            Some(prev) => {
                                if pc > param_counts[prev] {
                                    best_idx = Some(i);
                                }
                            }
                        }
                    } else if !is_variadic[i] && nargs == pc {
                        best_idx = Some(i);
                        break;
                    }
                }

                let idx = best_idx.ok_or_else(|| {
                    cljrs_value::ValueError::Other(format!(
                        "Wrong number of args ({nargs}) passed to IR closure"
                    ))
                })?;

                let subfunc = &subfuncs[idx];

                // Build full args: captures + call_args (+ rest list for variadic).
                let mut full_args = captured_values.to_vec();
                if is_variadic[idx] {
                    let pc = param_counts[idx];
                    // Fixed params.
                    for a in call_args[..pc.min(nargs)].iter() {
                        full_args.push(a.clone());
                    }
                    // Rest as a list.
                    let rest: Vec<Value> = if nargs > pc {
                        call_args[pc..].to_vec()
                    } else {
                        Vec::new()
                    };
                    full_args.push(Value::List(GcPtr::new(PersistentList::from_iter(rest))));
                } else {
                    full_args.extend_from_slice(call_args);
                }

                // Call back into the interpreter via callback::invoke infrastructure.
                // We need an Env, which we get from the callback context.
                let result = crate::env::callback::with_eval_context(|env| {
                    interpret_ir(subfunc, full_args, &closure_globals, &closure_ns, env)
                });
                match result {
                    Ok(v) => Ok(v),
                    Err(EvalError::Runtime(msg)) => Err(cljrs_value::ValueError::Other(msg)),
                    Err(EvalError::Thrown(v)) => Err(cljrs_value::ValueError::Thrown(v)),
                    Err(EvalError::Recur(vals)) => Err(cljrs_value::ValueError::Other(format!(
                        "recur from non-tail position ({} values)",
                        vals.len()
                    ))),
                    Err(other) => Err(cljrs_value::ValueError::Other(format!("{other}"))),
                }
            }
        }),
    };

    Ok(Value::NativeFunction(GcPtr::new(nf)))
}

/// Deep clone an IrFunction (it doesn't implement Clone due to Debug derive).
fn clone_ir_function(f: &IrFunction) -> IrFunction {
    IrFunction {
        name: f.name.clone(),
        params: f.params.clone(),
        blocks: f.blocks.clone(),
        next_var: f.next_var,
        next_block: f.next_block,
        span: f.span.clone(),
        subfunctions: f.subfunctions.iter().map(clone_ir_function).collect(),
        is_async: f.is_async,
        is_async_poll_fn: f.is_async_poll_fn,
        async_resume_blocks: f.async_resume_blocks.clone(),
        seed_reprs: f.seed_reprs.clone(),
        local_seed_reprs: f.local_seed_reprs.clone(),
    }
}

// ── Sentinel-aware call dispatch ────────────────────────────────────────────

/// Dispatch a generic callee value, intercepting sentinel `NativeFunction`s.
///
/// Several clojure.core entries (volatile!, vswap!, make-delay, etc.) are
/// sentinel stubs that unconditionally error when called normally — the real
/// work happens in `eval_call`'s special-form dispatch, which the IR
/// interpreter bypasses.  We intercept those by name here so that IR code
/// calling them works correctly.
fn dispatch_or_sentinel(
    callee: Value,
    args: Vec<Value>,
    globals: &Arc<GlobalEnv>,
    ns: &Arc<str>,
    env: &mut Env,
) -> EvalResult {
    if let Value::NativeFunction(nf) = &callee
        && is_sentinel(nf.get().name.as_ref())
    {
        return dispatch_sentinel_by_name(nf.get().name.as_ref(), args, globals, ns, env);
    }
    apply_value(&callee, args, env)
}

/// Dispatch a call to a sentinel operation by name, or fall through to a
/// global lookup + `apply_value` for non-sentinel names.
fn dispatch_sentinel_by_name(
    name: &str,
    args: Vec<Value>,
    globals: &Arc<GlobalEnv>,
    ns: &Arc<str>,
    env: &mut Env,
) -> EvalResult {
    // `(.method target args…)` interop: the lowerer emits these as
    // `CallDirect` with the dot-prefixed method name (see `lower_list` in
    // cljrs-ir).  Route to the tree-walker's method dispatch — args[0] is
    // the target object.
    if let Some(method) = name.strip_prefix('.')
        && !method.is_empty()
    {
        let Some((target, rest)) = args.split_first() else {
            return Err(EvalError::Runtime(format!(
                ".{method} requires a target object"
            )));
        };
        return crate::interp::apply::dispatch_method(method, target, rest);
    }
    match name {
        "volatile!" => crate::interp::apply::eval_volatile(args),
        "reset!" => crate::interp::apply::eval_reset_bang(args, env),
        "vreset!" => crate::interp::apply::eval_vreset_bang(args),
        "vswap!" => crate::interp::apply::eval_vswap_bang(args, env),
        "make-delay" => {
            let f = args.into_iter().next().ok_or_else(|| EvalError::Arity {
                name: "make-delay".into(),
                expected: "1".into(),
                got: 0,
            })?;
            crate::interp::apply::make_delay_from_fn(&f, globals.clone(), ns.clone())
        }
        "alter-var-root" => crate::interp::apply::eval_alter_var_root(args, env),
        "vary-meta" => crate::interp::apply::eval_vary_meta(args, env),
        "eval" => crate::interp::apply::eval_eval(args, env),
        "with-bindings*" => crate::interp::apply::eval_with_bindings_star(args, env),
        "send" | "send-off" => crate::interp::apply::eval_send_to_agent(args, env),
        _ => {
            let callee = load_global_value(globals, ns, name, ns)?;
            apply_value(&callee, args, env)
        }
    }
}

fn is_sentinel(name: &str) -> bool {
    matches!(
        name,
        "volatile!"
            | "reset!"
            | "vreset!"
            | "vswap!"
            | "make-delay"
            | "alter-var-root"
            | "vary-meta"
            | "eval"
            | "with-bindings*"
            | "send"
            | "send-off"
    )
}

// ── KnownFn dispatch ────────────────────────────────────────────────────────

/// Dispatch a call to a known built-in function.
///
/// This maps each `KnownFn` variant to the corresponding Rust builtin
/// from `builtins.rs`, or falls back to `apply_value` for complex cases.
fn dispatch_known_fn(known_fn: &KnownFn, args: Vec<Value>, env: &mut Env) -> EvalResult {
    match known_fn {
        // ── Arithmetic ──────────────────────────────────────────────────
        KnownFn::Add => builtin_arith(&args, "+"),
        KnownFn::Sub => builtin_arith(&args, "-"),
        KnownFn::Mul => builtin_arith(&args, "*"),
        KnownFn::Div => builtin_call_native("/", &args),
        KnownFn::Rem => builtin_arith(&args, "rem"),
        KnownFn::Mod => builtin_call_native("mod", &args),
        KnownFn::UncheckedAdd => builtin_arith(&args, "unchecked-add"),
        KnownFn::UncheckedSub => builtin_arith(&args, "unchecked-subtract"),
        KnownFn::UncheckedMul => builtin_arith(&args, "unchecked-multiply"),

        // ── Comparison ──────────────────────────────────────────────────
        KnownFn::Eq => {
            crate::env::gas::with_native_work(|| Value::Bool(args.len() == 2 && args[0] == args[1]))
                .map_err(value_error_to_eval_error)
        }
        KnownFn::CaseEq => {
            if args.len() != 2 {
                return Ok(Value::Bool(false));
            }
            let a = args[0].unwrap_meta();
            let b = args[1].unwrap_meta();
            let result = match (a, b) {
                (Value::Long(_) | Value::BigInt(_), Value::Long(_) | Value::BigInt(_)) => {
                    args[0] == args[1]
                }
                (Value::Double(_), Value::Double(_)) => args[0] == args[1],
                (Value::BigDecimal(_), Value::BigDecimal(_)) => args[0] == args[1],
                (Value::Ratio(_), Value::Ratio(_)) => args[0] == args[1],
                (
                    Value::Long(_)
                    | Value::BigInt(_)
                    | Value::Double(_)
                    | Value::BigDecimal(_)
                    | Value::Ratio(_),
                    Value::Long(_)
                    | Value::BigInt(_)
                    | Value::Double(_)
                    | Value::BigDecimal(_)
                    | Value::Ratio(_),
                ) => false,
                _ => args[0] == args[1],
            };
            Ok(Value::Bool(result))
        }
        KnownFn::Lt | KnownFn::Gt | KnownFn::Lte | KnownFn::Gte => builtin_compare(known_fn, &args),
        KnownFn::Identical => Ok(Value::Bool(
            args.len() == 2 && std::ptr::eq(&args[0] as *const _, &args[1] as *const _),
        )),

        // ── Type predicates ─────────────────────────────────────────────
        //
        // Every one of these looks through a metadata wrapper, exactly as the
        // tree-walker's `*?` builtins do — a promoted body must not answer
        // `(symbol? ^{:a 1} 'x)` differently from an interpreted one.
        KnownFn::IsNil => Ok(Value::Bool(matches!(
            args.first().map(Value::unwrap_meta),
            Some(Value::Nil)
        ))),
        KnownFn::IsSeq => Ok(Value::Bool(matches!(
            args.first().map(Value::unwrap_meta),
            Some(Value::List(_) | Value::Cons(_) | Value::ChunkedCons(_) | Value::LazySeq(_))
        ))),
        KnownFn::IsVector => Ok(Value::Bool(matches!(
            args.first().map(Value::unwrap_meta),
            Some(Value::Vector(_))
        ))),
        KnownFn::IsMap => Ok(Value::Bool(matches!(
            args.first().map(Value::unwrap_meta),
            Some(Value::Map(_))
        ))),
        KnownFn::IsNumber => Ok(Value::Bool(matches!(
            args.first().map(Value::unwrap_meta),
            Some(
                Value::Long(_)
                    | Value::Double(_)
                    | Value::BigInt(_)
                    | Value::Ratio(_)
                    | Value::BigDecimal(_)
            )
        ))),
        KnownFn::IsString => Ok(Value::Bool(matches!(
            args.first().map(Value::unwrap_meta),
            Some(Value::Str(_))
        ))),
        KnownFn::IsKeyword => Ok(Value::Bool(matches!(
            args.first().map(Value::unwrap_meta),
            Some(Value::Keyword(_))
        ))),
        KnownFn::IsSymbol => Ok(Value::Bool(matches!(
            args.first().map(Value::unwrap_meta),
            Some(Value::Symbol(_))
        ))),
        KnownFn::IsBool => Ok(Value::Bool(matches!(
            args.first().map(Value::unwrap_meta),
            Some(Value::Bool(_))
        ))),
        KnownFn::IsInt => Ok(Value::Bool(matches!(
            args.first().map(Value::unwrap_meta),
            Some(Value::Long(_))
        ))),

        // ── String ──────────────────────────────────────────────────────
        KnownFn::Str => {
            let s: String = args
                .iter()
                .map(|v| match v {
                    Value::Nil => String::new(),
                    Value::Str(s) => s.get().to_string(),
                    Value::Char(c) => c.to_string(),
                    other => format!("{}", cljrs_value::value::PrintValue(other)),
                })
                .collect();
            Ok(Value::Str(GcPtr::new(s)))
        }

        // ── Collection construction ─────────────────────────────────────
        KnownFn::Vector => Ok(Value::Vector(GcPtr::new(PersistentVector::from_iter(args)))),
        KnownFn::HashMap => {
            let pairs: Vec<(Value, Value)> = args
                .chunks(2)
                .map(|c| (c[0].clone(), c.get(1).cloned().unwrap_or(Value::Nil)))
                .collect();
            Ok(Value::Map(MapValue::from_pairs(pairs)))
        }
        KnownFn::HashSet => Ok(Value::Set(SetValue::Hash(GcPtr::new(
            PersistentHashSet::from_iter(args),
        )))),
        KnownFn::List => Ok(Value::List(GcPtr::new(PersistentList::from_iter(args)))),

        // ── Collection operations ───────────────────────────────────────
        KnownFn::Get => {
            let result = builtin_call_native("get", &args)?;
            Ok(result)
        }
        KnownFn::Nth => builtin_call_native("nth", &args),
        KnownFn::NthLenient => {
            // A missing position uses the nil default. Realization can still fail.
            let mut args = args;
            args.push(Value::Nil);
            builtin_call_native("nth", &args)
        }
        KnownFn::KwargsMap => {
            let rest = args.into_iter().next().unwrap_or(Value::Nil);
            let items =
                value_to_seq_vec(&rest).map_err(crate::env::error::value_error_to_eval_error)?;
            Value::from_kwargs_rest(items).map_err(value_error_to_eval_error)
        }
        KnownFn::Aget => builtin_call_native("aget", &args),
        KnownFn::Aset => builtin_call_native("aset", &args),
        KnownFn::Alength => builtin_call_native("alength", &args),
        KnownFn::Count => builtin_call_native("count", &args),
        KnownFn::CountFilter => {
            // Synthesized fused op == (count (filter pred coll)).
            let filter_fn = load_builtin(env, "filter")?;
            let seq = apply_value(&filter_fn, args, env)?;
            builtin_call_native("count", &[seq])
        }
        KnownFn::IntoFilter | KnownFn::IntoMapcat | KnownFn::IntoMap => {
            // Synthesized fused ops == (into to (filter|mapcat|map f coll)).
            let hof = match known_fn {
                KnownFn::IntoFilter => "filter",
                KnownFn::IntoMapcat => "mapcat",
                _ => "map",
            };
            let mut args = args;
            let to = args.remove(0);
            let hof_fn = load_builtin(env, hof)?;
            let seq = apply_value(&hof_fn, args, env)?;
            let into_fn = load_builtin(env, "into")?;
            apply_value(&into_fn, vec![to, seq], env)
        }
        KnownFn::Contains => builtin_call_native("contains?", &args),
        KnownFn::Assoc => builtin_call_native("assoc", &args),
        KnownFn::Dissoc => builtin_call_native("dissoc", &args),
        KnownFn::Conj => builtin_call_native("conj", &args),
        KnownFn::Disj => builtin_call_native("disj", &args),
        KnownFn::First => builtin_call_native("first", &args),
        KnownFn::Rest => builtin_call_native("rest", &args),
        KnownFn::Next => builtin_call_native("next", &args),
        KnownFn::Cons => builtin_call_native("cons", &args),
        KnownFn::Seq => builtin_call_native("seq", &args),
        KnownFn::Keys => builtin_call_native("keys", &args),
        KnownFn::Vals => builtin_call_native("vals", &args),
        KnownFn::Merge => builtin_call_native("merge", &args),
        KnownFn::Update => builtin_call_native("update", &args),
        KnownFn::GetIn => builtin_call_native("get-in", &args),
        KnownFn::AssocIn => builtin_call_native("assoc-in", &args),
        KnownFn::Concat => builtin_call_native("concat", &args),
        KnownFn::Reverse => builtin_call_native("reverse", &args),
        KnownFn::Frequencies => builtin_call_native("frequencies", &args),
        KnownFn::Zipmap => builtin_call_native("zipmap", &args),

        // ── Transient operations ────────────────────────────────────────
        KnownFn::Transient => builtin_call_native("transient", &args),
        KnownFn::AssocBang => builtin_call_native("assoc!", &args),
        KnownFn::ConjBang => builtin_call_native("conj!", &args),
        KnownFn::PersistentBang => builtin_call_native("persistent!", &args),

        // ── Sequence operations ─────────────────────────────────────────
        KnownFn::Take => builtin_call_native("take", &args),
        KnownFn::Drop => builtin_call_native("drop", &args),
        KnownFn::Range1 | KnownFn::Range2 | KnownFn::Range3 => builtin_call_native("range", &args),
        KnownFn::LazySeq => {
            // `(lazy-seq f)` wraps a zero-arg Clojure fn in a LazySeq.  The
            // builtin `make-lazy-seq` registered in clojure.core is a
            // sentinel that intentionally errors (it's only callable
            // through eval_call's special dispatch); from the IR
            // interpreter we need to construct the LazySeq directly.
            if let Some(f) = args.first() {
                crate::env::callback::with_eval_context(|env| {
                    crate::interp::apply::make_lazy_seq_from_fn(
                        f,
                        env.globals.clone(),
                        env.current_ns.clone(),
                    )
                })
            } else {
                Ok(Value::Nil)
            }
        }

        // ── Atom operations ─────────────────────────────────────────────
        KnownFn::Atom => builtin_call_native("atom", &args),
        KnownFn::Deref | KnownFn::AtomDeref => {
            if let Some(v) = args.into_iter().next() {
                crate::interp::eval::deref_value(v)
            } else {
                Ok(Value::Nil)
            }
        }
        KnownFn::AtomReset => crate::interp::apply::eval_reset_bang(args, env),
        KnownFn::AtomSwap => crate::interp::apply::eval_swap_bang(args, env),

        // ── I/O ─────────────────────────────────────────────────────────
        KnownFn::Println => builtin_call_native("println", &args),
        KnownFn::Pr => builtin_call_native("pr", &args),
        KnownFn::Prn => builtin_call_native("prn", &args),
        KnownFn::Print => builtin_call_native("print", &args),

        // ── HOFs (need env for callbacks) ───────────────────────────────
        KnownFn::Map
        | KnownFn::Filter
        | KnownFn::Mapv
        | KnownFn::Filterv
        | KnownFn::Reduce2
        | KnownFn::Reduce3
        | KnownFn::Some
        | KnownFn::Every
        | KnownFn::Into
        | KnownFn::Into3
        | KnownFn::Sort
        | KnownFn::SortBy
        | KnownFn::GroupBy
        | KnownFn::Partition2
        | KnownFn::Partition3
        | KnownFn::Partition4
        | KnownFn::Keep
        | KnownFn::Remove
        | KnownFn::MapIndexed
        | KnownFn::Juxt
        | KnownFn::Comp
        | KnownFn::Partial
        | KnownFn::Complement => {
            let fn_name = known_fn_to_name(known_fn);
            let callee = load_builtin(env, fn_name)?;
            apply_value(&callee, args, env)
        }

        KnownFn::Apply => {
            if args.len() < 2 {
                return Err(EvalError::Arity {
                    name: "apply".into(),
                    expected: "2+".into(),
                    got: args.len(),
                });
            }
            let mut args = args;
            let f = args.remove(0);
            let last = args.pop().unwrap();
            let spread = crate::interp::destructure::value_to_seq_vec(&last)
                .map_err(crate::env::error::value_error_to_eval_error)?;
            args.extend(spread);
            apply_value(&f, args, env)
        }

        // ── Dynamic binding / exception handling ────────────────────────
        KnownFn::SetBangVar => builtin_call_native("set!", &args),
        KnownFn::WithBindings => eval_ir_with_bindings(args, env),
        KnownFn::TryCatchFinally => eval_ir_try_catch_finally(args, env),
        // `(with-out-str body…)` — the lowerer wraps the body in a zero-arg
        // thunk.  Capture output around the call, exactly like the
        // tree-walker's eval_with_out_str and the compiled tier's
        // rt_with_out_str.  (clojure.core's `with-out-str` var is a nil stub
        // — the tree-walker intercepts the form before the var is ever
        // called — so dispatching to it by name silently returned nil.)
        KnownFn::WithOutStr => {
            let body = args.into_iter().next().unwrap_or(Value::Nil);
            crate::builtins::builtins::push_output_capture();
            let result = apply_value(&body, vec![], env);
            let captured = crate::builtins::builtins::pop_output_capture().unwrap_or_default();
            // Propagate errors, but only after the capture frame is popped.
            result?;
            Ok(Value::Str(GcPtr::new(captured)))
        }
        // Analysis-only KnownFns: variants the analyzer cares about but
        // the interpreter has no specialised path for.  Fall back to a
        // dynamic lookup of the builtin by name.
        KnownFn::IsEmpty
        | KnownFn::Peek
        | KnownFn::Pop
        | KnownFn::Vec
        | KnownFn::Mapcat
        | KnownFn::Repeatedly => {
            let fn_name = known_fn_to_name(known_fn);
            let callee = load_builtin(env, fn_name)?;
            apply_value(&callee, args, env)
        }
    }
}

// ── Helpers for KnownFn dispatch ────────────────────────────────────────────

/// Handle `KnownFn::WithBindings` emitted by `lower-binding`.
///
/// The ANF lowerer emits flat args `[var0, val0, var1, val1, ..., body-fn]`.
/// This is different from the `with-bindings*` public API which takes a map,
/// so we assemble the frame here rather than delegating to eval_with_bindings_star.
fn eval_ir_with_bindings(args: Vec<Value>, env: &mut Env) -> EvalResult {
    use std::collections::HashMap;
    if args.is_empty() {
        return Err(EvalError::Arity {
            name: "with-bindings".into(),
            expected: "1+".into(),
            got: 0,
        });
    }
    // Last arg is the body thunk; preceding args are (Var, value) pairs.
    let body = args.last().unwrap().clone();
    let pairs = &args[..args.len() - 1];
    if !pairs.len().is_multiple_of(2) {
        return Err(EvalError::Runtime(
            "with-bindings: odd number of var/val pairs".into(),
        ));
    }
    let mut frame: HashMap<usize, Value> = HashMap::new();
    for chunk in pairs.chunks(2) {
        if let Value::Var(vp) = &chunk[0] {
            frame.insert(crate::env::dynamics::var_key_of(vp), chunk[1].clone());
        } else {
            return Err(EvalError::Runtime(format!(
                "with-bindings: binding key must be a Var, got {}",
                chunk[0].type_name()
            )));
        }
    }
    let _guard = crate::env::dynamics::push_frame(frame);
    crate::env::apply::apply_value(&body, vec![], env)
}

/// Handle `KnownFn::TryCatchFinally` emitted by `lower_try`.
///
/// Args are `[body-fn, catch-fn-or-nil, finally-fn-or-nil]`.  The body thunk
/// is called with no arguments.  On a thrown exception the catch thunk (if not
/// nil) is called with the exception value as its sole argument.  The finally
/// thunk (if not nil) is always called with no arguments before returning.
fn eval_ir_try_catch_finally(args: Vec<Value>, env: &mut Env) -> EvalResult {
    let body = args.first().cloned().unwrap_or(Value::Nil);
    let catch_fn = args.get(1).cloned().unwrap_or(Value::Nil);
    let finally_fn = args.get(2).cloned().unwrap_or(Value::Nil);

    let body_result = apply_value(&body, vec![], env);

    let ret = match body_result {
        Ok(val) => Ok(val),
        Err(EvalError::Thrown(thrown_val)) => {
            if matches!(catch_fn, Value::Nil) {
                Err(EvalError::Thrown(thrown_val))
            } else {
                apply_value(&catch_fn, vec![thrown_val], env)
            }
        }
        err => err,
    };

    if !matches!(finally_fn, Value::Nil) {
        let _ = apply_value(&finally_fn, vec![], env);
    }

    ret
}

/// Call a native builtin by name from the global environment.
fn builtin_call_native(name: &str, args: &[Value]) -> EvalResult {
    // Use the callback infrastructure to get an eval context.
    crate::env::callback::with_eval_context(|env| {
        let callee = load_builtin(env, name)?;
        if let Value::NativeFunction(nf) = &callee {
            (nf.get().func)(args).map_err(crate::env::error::value_error_to_eval_error)
        } else {
            apply_value(&callee, args.to_vec(), env)
        }
    })
}

/// Look up a builtin function by name in the global environment.
fn load_builtin(env: &Env, name: &str) -> EvalResult {
    env.globals
        .lookup_in_ns("clojure.core", name)
        .ok_or_else(|| EvalError::Runtime(format!("IR interpreter: builtin not found: {name}")))
}

/// Map KnownFn variants to their Clojure function names.
fn known_fn_to_name(kf: &KnownFn) -> &'static str {
    match kf {
        KnownFn::Map => "map",
        KnownFn::Filter => "filter",
        KnownFn::Mapv => "mapv",
        KnownFn::Filterv => "filterv",
        KnownFn::Reduce2 | KnownFn::Reduce3 => "reduce",
        KnownFn::Some => "some",
        KnownFn::Every => "every?",
        KnownFn::Into | KnownFn::Into3 => "into",
        KnownFn::Sort => "sort",
        KnownFn::SortBy => "sort-by",
        KnownFn::GroupBy => "group-by",
        KnownFn::Partition2 | KnownFn::Partition3 | KnownFn::Partition4 => "partition",
        KnownFn::Keep => "keep",
        KnownFn::Remove => "remove",
        KnownFn::MapIndexed => "map-indexed",
        KnownFn::Juxt => "juxt",
        KnownFn::Comp => "comp",
        KnownFn::Partial => "partial",
        KnownFn::Complement => "complement",
        KnownFn::Apply => "apply",
        KnownFn::WithBindings => "with-bindings*",
        KnownFn::WithOutStr => "with-out-str",
        KnownFn::TryCatchFinally => "try",
        KnownFn::SetBangVar => "set!",
        KnownFn::CaseEq => "case=",
        KnownFn::IsEmpty => "empty?",
        KnownFn::Peek => "peek",
        KnownFn::Pop => "pop",
        KnownFn::Vec => "vec",
        KnownFn::Mapcat => "mapcat",
        KnownFn::Repeatedly => "repeatedly",
        _ => "unknown",
    }
}

/// Arithmetic dispatch for +, -, *, rem and the wrapping variants.
fn builtin_arith(args: &[Value], op: &str) -> EvalResult {
    if args.len() != 2 {
        return builtin_call_native(op, args);
    }
    let (a, b) = (&args[0], &args[1]);
    match (a, b) {
        (Value::Long(x), Value::Long(y)) => match op {
            // Plain arithmetic promotes to BigInt on overflow. Keep the fast
            // Long path for the common case and use the canonical builtin for
            // the result-type-changing slow path.
            "+" => match x.checked_add(*y) {
                Some(value) => Ok(Value::Long(value)),
                None => promoting_arith_slow_path(op, args),
            },
            "-" => match x.checked_sub(*y) {
                Some(value) => Ok(Value::Long(value)),
                None => promoting_arith_slow_path(op, args),
            },
            "*" => match x.checked_mul(*y) {
                Some(value) => Ok(Value::Long(value)),
                None => promoting_arith_slow_path(op, args),
            },
            "unchecked-add" => Ok(Value::Long(x.wrapping_add(*y))),
            "unchecked-subtract" => Ok(Value::Long(x.wrapping_sub(*y))),
            "unchecked-multiply" => Ok(Value::Long(x.wrapping_mul(*y))),
            "rem" => {
                if *y == 0 {
                    Err(EvalError::Runtime("Divide by zero".to_string()))
                } else {
                    Ok(Value::Long(x % y))
                }
            }
            _ => builtin_call_native(op, args),
        },
        (Value::Double(x), Value::Double(y)) => match op {
            "+" | "unchecked-add" => Ok(Value::Double(x + y)),
            "-" | "unchecked-subtract" => Ok(Value::Double(x - y)),
            "*" | "unchecked-multiply" => Ok(Value::Double(x * y)),
            "rem" => Ok(Value::Double(x % y)),
            _ => builtin_call_native(op, args),
        },
        (Value::Long(x), Value::Double(y)) => {
            let x = *x as f64;
            match op {
                "+" | "unchecked-add" => Ok(Value::Double(x + y)),
                "-" | "unchecked-subtract" => Ok(Value::Double(x - y)),
                "*" | "unchecked-multiply" => Ok(Value::Double(x * y)),
                "rem" => Ok(Value::Double(x % y)),
                _ => builtin_call_native(op, args),
            }
        }
        (Value::Double(x), Value::Long(y)) => {
            let y = *y as f64;
            match op {
                "+" | "unchecked-add" => Ok(Value::Double(*x + y)),
                "-" | "unchecked-subtract" => Ok(Value::Double(*x - y)),
                "*" | "unchecked-multiply" => Ok(Value::Double(*x * y)),
                "rem" => Ok(Value::Double(*x % y)),
                _ => builtin_call_native(op, args),
            }
        }
        _ => builtin_call_native(op, args),
    }
}

fn promoting_arith_slow_path(op: &str, args: &[Value]) -> EvalResult {
    let result = match op {
        "+" => crate::builtins::builtins::builtin_add(args),
        "-" => crate::builtins::builtins::builtin_sub(args),
        "*" => crate::builtins::builtins::builtin_mul(args),
        _ => unreachable!("non-promoting arithmetic slow path: {op}"),
    };
    result.map_err(crate::env::error::value_error_to_eval_error)
}

/// Comparison dispatch for <, >, <=, >=.
fn builtin_compare(known_fn: &KnownFn, args: &[Value]) -> EvalResult {
    if args.len() != 2 {
        return Ok(Value::Bool(false));
    }
    let (a, b) = (&args[0], &args[1]);
    let result = match (a, b) {
        (Value::Long(x), Value::Long(y)) => match known_fn {
            KnownFn::Lt => x < y,
            KnownFn::Gt => x > y,
            KnownFn::Lte => x <= y,
            KnownFn::Gte => x >= y,
            _ => false,
        },
        (Value::Double(x), Value::Double(y)) => match known_fn {
            KnownFn::Lt => x < y,
            KnownFn::Gt => x > y,
            KnownFn::Lte => x <= y,
            KnownFn::Gte => x >= y,
            _ => false,
        },
        (Value::Long(x), Value::Double(y)) => {
            let x = *x as f64;
            match known_fn {
                KnownFn::Lt => x < *y,
                KnownFn::Gt => x > *y,
                KnownFn::Lte => x <= *y,
                KnownFn::Gte => x >= *y,
                _ => false,
            }
        }
        (Value::Double(x), Value::Long(y)) => {
            let y = *y as f64;
            match known_fn {
                KnownFn::Lt => *x < y,
                KnownFn::Gt => *x > y,
                KnownFn::Lte => *x <= y,
                KnownFn::Gte => *x >= y,
                _ => false,
            }
        }
        _ => {
            // Delegate to the native comparison function for all other types
            // (BigInt, Ratio, mixed, etc.) so they compare correctly.
            let op = match known_fn {
                KnownFn::Lt => "<",
                KnownFn::Gt => ">",
                KnownFn::Lte => "<=",
                KnownFn::Gte => ">=",
                _ => return Ok(Value::Bool(false)),
            };
            return builtin_call_native(op, args);
        }
    };
    Ok(Value::Bool(result))
}

// IR lowering

/// Eagerly lower all arities of a function to IR, storing the results
/// in the IR cache.  Failures are silently recorded as `Unsupported`.
///
/// Only lowers once the runtime has left its bootstrap and raised the tier
/// state to [`crate::TierState::Ir`] or above; the gate is applied by
/// `GlobalEnv::on_fn_defined`, which is this function's only caller.
pub(crate) fn eager_lower_fn(f: &CljxFn, env: &mut Env) {
    use crate::tiered::apply::IR_LOWERING_ACTIVE;
    let mut lowered = 0;
    let mut cached = 0;
    let mut failed = 0;

    // Skip if eager lowering is disabled.
    if !crate::tiered::apply::eager_lower_enabled() {
        return;
    }

    tracing::trace!(target: "ir", "eager_lower_fn {:?}", f.name);

    // Don't lower macros (they operate on forms, not values).
    if f.is_macro {
        tracing::debug!(target: "ir", "not lowering macro: {:?}", f.name);
        return;
    }

    // Don't lower closures that capture variables from an enclosing scope.
    // lower-fn-body only knows about the explicit arity params; captured names
    // are invisible to it, so any reference to a capture would be emitted as
    // LoadGlobal(defining-ns, name) — which either resolves to the wrong var or
    // fails at runtime with "var not found".  Top-level defns have no captures,
    // so they are safe to lower.  Inner closures will fall back to tree-walking.
    if !f.closed_over_names.is_empty() {
        return;
    }

    // Don't nest lowering calls.
    if IR_LOWERING_ACTIVE.get() {
        tracing::trace!(target: "ir", "lowering active, not continuing");
        return;
    }

    IR_LOWERING_ACTIVE.set(true);

    // Arities lowered in this call, collected for the cross-defn registry
    // (param_count, is_variadic, ir).
    let mut registered: Vec<crate::tiered::defn_registry::ArityRegistration> = Vec::new();

    // Hold the tier state by `Arc` rather than borrowing it out of `env`,
    // which the lowering call below needs mutably.
    let tiers = env.globals.tiers().clone();
    let ir_cache = tiers.ir_cache();

    for arity in &f.arities {
        let arity_id = arity.ir_arity_id;
        if !ir_cache.should_attempt(arity_id) {
            cached += 1;
            // Keep already-cached arities in the registration so a partial
            // re-lower doesn't drop them from the cross-defn registry.
            if let Some(ir) = ir_cache.get(arity_id) {
                registered.push((arity_id, arity.params.len(), arity.rest_param.is_some(), ir));
            }
            continue;
        }

        // Destructured params are expanded into explicit IR-prologue bindings by
        // lower_and_optimize_arity (passing the patterns below), so they no
        // longer force a tree-walk fallback.

        match crate::tiered::lower::lower_and_optimize_arity_tracked(
            f.name.as_deref(),
            &arity.params,
            arity.rest_param.as_ref(),
            &arity.destructure_params,
            arity.destructure_rest.as_ref(),
            &arity.body,
            &f.defining_ns,
            env,
            f.is_async,
        ) {
            Ok((mut ir_func, used_externals)) => {
                // Attach static primitive type-hint seeds so the JIT can skip
                // its profiling warmup and guard/unbox these params directly.
                ir_func.seed_reprs =
                    crate::tiered::lower::seed_reprs_from_hints(&arity.param_hints);
                let ir_func = Arc::new(ir_func);
                ir_cache.store(arity_id, ir_func.clone());
                // The lowering specialized against these defns — invalidate
                // it (and re-lower lazily) if any of them is rebound.
                crate::tiered::defn_registry::record_dependents(
                    env.globals.id(),
                    arity_id,
                    used_externals,
                );
                registered.push((
                    arity_id,
                    arity.params.len(),
                    arity.rest_param.is_some(),
                    ir_func,
                ));
                lowered += 1;
            }
            Err(_) => {
                ir_cache.store_unsupported(arity_id);
                failed += 1;
            }
        }
    }

    // Publish this defn so later lowerings of *other* functions can
    // region-promote calls into it (stage 4).  Anonymous, async, or capturing
    // fns are not callable cross-defn by name, so skip them.
    if !f.is_async
        && !registered.is_empty()
        && let Some(name) = f.name.as_deref()
    {
        crate::tiered::defn_registry::install_invalidation_hook();
        crate::tiered::defn_registry::register_defn(
            env.globals.id(),
            &f.defining_ns,
            &Arc::from(name),
            registered,
        );
    }

    tracing::debug!(
        target: "ir",
        "ir complete {:?} lowered:{} cached:{} failed:{}",
        f.name,
        lowered,
        cached,
        failed
    );

    IR_LOWERING_ACTIVE.set(false);
}

#[cfg(test)]
mod arith_tests {
    use super::builtin_arith;
    use cljrs_value::Value;

    #[test]
    fn checked_add_overflow_promotes() {
        let r = builtin_arith(&[Value::Long(i64::MAX), Value::Long(1)], "+");
        assert!(matches!(r, Ok(Value::BigInt(_))), "+ overflow must promote");
    }

    #[test]
    fn checked_mul_overflow_promotes() {
        let r = builtin_arith(&[Value::Long(i64::MAX), Value::Long(2)], "*");
        assert!(matches!(r, Ok(Value::BigInt(_))), "* overflow must promote");
    }

    #[test]
    fn checked_add_normal_ok() {
        let r = builtin_arith(&[Value::Long(3), Value::Long(4)], "+").unwrap();
        assert_eq!(r, Value::Long(7));
    }

    #[test]
    fn unchecked_add_wraps() {
        let r = builtin_arith(&[Value::Long(i64::MAX), Value::Long(1)], "unchecked-add").unwrap();
        assert_eq!(r, Value::Long(i64::MIN));
    }

    #[test]
    fn unchecked_multiply_wraps() {
        let r = builtin_arith(
            &[Value::Long(i64::MAX), Value::Long(2)],
            "unchecked-multiply",
        )
        .unwrap();
        assert_eq!(r, Value::Long(-2));
    }
}

#[cfg(test)]
mod retirement_tests {
    use super::*;
    use cljrs_ir::{Block, Terminator};

    fn run(ir: &IrFunction, args: Vec<Value>) -> (Value, Env) {
        let _mutator = cljrs_gc::register_mutator();
        let globals = crate::Runtime::builder().build().unwrap().into_globals();
        let mut env = Env::new(globals.clone(), "user");
        env.push_frame();
        for ((name, _), arg) in ir.params.iter().zip(&args) {
            env.bind(name.clone(), arg.clone());
        }
        let liveness = Arc::new(cljrs_ir::liveness::analyze_function(ir).unwrap());
        let value = interpret_ir_with_liveness(
            ir,
            args,
            &globals,
            &Arc::from("user"),
            &mut env,
            None,
            Some(liveness),
        )
        .unwrap();
        (value, env)
    }

    #[test]
    fn parameter_binding_retires_even_when_used_in_the_entry_block() {
        let mut f = IrFunction::new(None, None);
        let entry = f.fresh_block();
        let param = f.fresh_var();
        let result = f.fresh_var();
        f.params.push((Arc::from("x"), param));
        f.blocks.push(Block {
            id: entry,
            phis: vec![],
            insts: vec![Inst::CallKnown(
                result,
                cljrs_ir::KnownFn::Add,
                vec![param, param],
            )],
            terminator: Terminator::Return(result),
        });
        let (result, env) = run(&f, vec![Value::Long(21)]);
        assert_eq!(
            result,
            Value::Long(42),
            "register must retain the argument until its use"
        );
        assert_eq!(env.lookup("x"), Some(Value::Nil));
    }

    #[test]
    fn absent_liveness_keeps_parameter_binding() {
        let _mutator = cljrs_gc::register_mutator();
        let globals = crate::Runtime::builder().build().unwrap().into_globals();
        let mut env = Env::new(globals.clone(), "user");
        env.push_frame();
        env.bind(Arc::from("x"), Value::Long(42));
        let mut f = IrFunction::new(None, None);
        let entry = f.fresh_block();
        let param = f.fresh_var();
        f.params.push((Arc::from("x"), param));
        f.blocks.push(Block {
            id: entry,
            phis: vec![],
            insts: vec![],
            terminator: Terminator::Return(param),
        });
        assert_eq!(
            interpret_ir(
                &f,
                vec![Value::Long(42)],
                &globals,
                &Arc::from("user"),
                &mut env
            )
            .unwrap(),
            Value::Long(42)
        );
        assert_eq!(env.lookup("x"), Some(Value::Long(42)));
    }

    #[cfg(not(feature = "no-gc"))]
    #[test]
    fn straight_line_last_use_releases_parameter_at_gc_safepoint() {
        use cljrs_gc::{GcPtr, HEAP};
        use cljrs_value::{Arity, NativeFn, collections::PersistentVector};

        let _mutator = cljrs_gc::register_mutator();
        let globals = crate::Runtime::builder().build().unwrap().into_globals();
        globals.intern(
            "user",
            "count-after-gc".into(),
            Value::NativeFunction(GcPtr::new(NativeFn::with_closure(
                "count-after-gc",
                Arity::Fixed(0),
                |_| {
                    crate::env::callback::with_eval_context(|env| {
                        crate::env::gc_roots::force_collect(env);
                        crate::env::gc_roots::force_collect(env);
                        Ok(())
                    })
                    .unwrap();
                    Ok(Value::Long(HEAP.count() as i64))
                },
            ))),
        );

        let measure = |keep_live: bool, use_liveness: bool| {
            let mut f = IrFunction::new(None, None);
            let entry = f.fresh_block();
            let param = f.fresh_var();
            let first_use = f.fresh_var();
            let probe = f.fresh_var();
            let count = f.fresh_var();
            let second_use = f.fresh_var();
            f.params.push((Arc::from("x"), param));
            let mut insts = vec![
                Inst::CallKnown(first_use, cljrs_ir::KnownFn::IsNil, vec![param]),
                Inst::LoadGlobal(probe, Arc::from("user"), Arc::from("count-after-gc")),
                Inst::Call(count, probe, vec![]),
            ];
            if keep_live {
                insts.push(Inst::CallKnown(
                    second_use,
                    cljrs_ir::KnownFn::IsNil,
                    vec![param],
                ));
            }
            f.blocks.push(Block {
                id: entry,
                phis: vec![],
                insts,
                terminator: Terminator::Return(count),
            });
            let mut env = Env::new(globals.clone(), "user");
            env.push_frame();
            let frame = cljrs_gc::push_alloc_frame();
            let vector: PersistentVector = (0..4000)
                .map(|i| Value::Str(GcPtr::new(format!("object-{i}"))))
                .collect();
            let argument = Value::Vector(GcPtr::new(vector));
            env.bind(Arc::from("x"), argument.clone());
            let _env_root = crate::env::gc_roots::push_env_root(&env);
            frame.release();
            let live =
                use_liveness.then(|| Arc::new(cljrs_ir::liveness::analyze_function(&f).unwrap()));
            crate::env::callback::push_eval_context(&env);
            let result = interpret_ir_with_liveness(
                &f,
                vec![argument],
                &globals,
                &Arc::from("user"),
                &mut env,
                None,
                live,
            )
            .unwrap();
            crate::env::callback::pop_eval_context();
            let Value::Long(count) = result else {
                panic!("expected heap count")
            };
            count
        };
        let released = measure(false, true);
        let retained = measure(true, true);
        let without_liveness = measure(false, false);
        assert!(
            retained - released >= 3500,
            "live register should retain the objects: released={released}, retained={retained}"
        );
        assert!(
            without_liveness - released >= 3500,
            "disabling retirement must retain the objects: released={released}, without_liveness={without_liveness}"
        );
    }

    #[test]
    fn load_local_keeps_named_parameter() {
        let mut f = IrFunction::new(None, None);
        let entry = f.fresh_block();
        let param = f.fresh_var();
        let loaded = f.fresh_var();
        f.params.push((Arc::from("x"), param));
        f.blocks.push(Block {
            id: entry,
            phis: vec![],
            insts: vec![Inst::LoadLocal(loaded, Arc::from("x"))],
            terminator: Terminator::Return(loaded),
        });
        assert_eq!(run(&f, vec![Value::Long(42)]).0, Value::Long(42));
    }

    #[test]
    fn duplicate_parameters_do_not_retire_shadowing_slot() {
        let mut f = IrFunction::new(None, None);
        let entry = f.fresh_block();
        let first = f.fresh_var();
        let second = f.fresh_var();
        f.params = vec![(Arc::from("x"), first), (Arc::from("x"), second)];
        f.blocks.push(Block {
            id: entry,
            phis: vec![],
            insts: vec![],
            terminator: Terminator::Return(second),
        });
        let (result, env) = run(&f, vec![Value::Long(1), Value::Long(2)]);
        assert_eq!(result, Value::Long(2));
        assert_eq!(env.lookup("x"), Some(Value::Long(2)));
    }
    #[test]
    fn subfunction_load_local_must_preserve_outer_binding() {
        let mut inner = IrFunction::new(Some(Arc::from("inner")), None);
        let ib = inner.fresh_block();
        let rparam = inner.fresh_var();
        let v = inner.fresh_var();
        inner.blocks.push(Block {
            id: ib,
            phis: vec![],
            insts: vec![
                Inst::RegionParam(rparam),
                Inst::LoadLocal(v, Arc::from("x")),
            ],
            terminator: Terminator::Return(v),
        });
        let mut outer = IrFunction::new(None, None);
        let ob = outer.fresh_block();
        let x = outer.fresh_var();
        let region = outer.fresh_var();
        let result = outer.fresh_var();
        let is_nil = outer.fresh_var();
        outer.params.push((Arc::from("x"), x));
        outer.subfunctions.push(inner);
        outer.blocks.push(Block {
            id: ob,
            phis: vec![],
            insts: vec![
                Inst::RegionStart(region),
                Inst::CallWithRegion(result, Arc::from("inner"), vec![], region),
                Inst::CallKnown(is_nil, cljrs_ir::KnownFn::IsNil, vec![result]),
                Inst::RegionEnd(region),
            ],
            terminator: Terminator::Return(is_nil),
        });
        cljrs_ir::verify::verify_fn_refs(&outer).unwrap();
        let _mutator = cljrs_gc::register_mutator();
        let globals = crate::Runtime::builder().build().unwrap().into_globals();
        let mut env = Env::new(globals.clone(), "user");
        env.push_frame();
        env.bind(Arc::from("x"), Value::Long(42));
        let conservative = interpret_ir(
            &outer,
            vec![Value::Long(42)],
            &globals,
            &Arc::from("user"),
            &mut env,
        )
        .unwrap();
        assert_eq!(conservative, Value::Bool(false));
        assert_eq!(run(&outer, vec![Value::Long(42)]).0, conservative);
    }
}
