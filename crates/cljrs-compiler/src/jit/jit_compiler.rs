//! Compile a single [`IrFunction`] to native code via Cranelift JIT.

use cranelift_jit::{ArenaMemoryProvider, JITBuilder, JITModule};
use cranelift_module::{FuncId, Module};

use crate::codegen::new_compiler_from_module;
use crate::rt_abi;
use crate::typeinfer::Repr;
use cljrs_ir::IrFunction;

/// A successfully compiled JIT function.
///
/// The `JITModule` inside owns the executable memory; it must remain alive for
/// as long as `fn_ptr` may be called.  The code cache (`code_cache.rs`) takes
/// ownership and, once the code is stale and no frame executes it, reclaims the
/// memory via [`JITModule::free_memory`] at a stop-the-world safepoint.
pub(crate) struct CompiledFn {
    pub(crate) fn_ptr: *const (),
    /// Owns the executable memory; reclaimed via `module.free_memory()`.
    pub(crate) module: JITModule,
    /// Machine-code size in bytes (for memory accounting / diagnostics).
    pub(crate) code_size: u32,
}

// SAFETY: `fn_ptr` points into `JITModule`'s memory-mapped code section, which
// the owned `JITModule` keeps alive.  The function can be called from any thread
// that holds the pointer; the module is `Send`.
unsafe impl Send for CompiledFn {}

/// Address space reserved for one module's code and data.  Only the pages a
/// module actually fills are ever committed.
const MODULE_ARENA_BYTES: usize = 16 << 20;

/// A `JITBuilder` with the runtime symbols registered and all of the module's
/// memory drawn from one contiguous reservation.
///
/// The default provider allocates code and constant data separately from the
/// system allocator.  Once the managed heap has grown by gigabytes the two can
/// land more than 2 GiB apart, beyond the reach of a PC-relative reference:
/// relocation then panics, and whatever was being compiled stays interpreted
/// for the rest of the process.
fn new_jit_builder() -> Result<JITBuilder, String> {
    let mut builder = JITBuilder::new(cranelift_module::default_libcall_names())
        .map_err(|e| format!("JITBuilder::new: {e}"))?;
    let arena = ArenaMemoryProvider::new_with_size(MODULE_ARENA_BYTES)
        .map_err(|e| format!("reserve JIT memory: {e}"))?;
    builder.memory_provider(Box::new(arena));

    // Register all rt_abi runtime bridge symbols so JIT-emitted IMPORT calls
    // resolve in-process.  Without explicit registration, dlsym would be used;
    // on most platforms, static-binary symbols are not dlsym-visible.
    register_rt_abi_symbols(&mut builder);
    Ok(builder)
}

/// Compile `ir_func` to native code, returning the function pointer and the
/// owning module.  `func_name` only names the symbol inside this module
/// (each compilation gets its own `JITModule`).
///
/// `specs` are the per-parameter type specializations (Phase 10.6) for the
/// *top-level* function only; subfunctions (closures, region variants) are
/// always compiled generically.  Pass `&[]` for an unspecialized compile.
pub(crate) fn compile_jit(
    func_name: &str,
    ir_func: &IrFunction,
    specs: &[Repr],
) -> Result<CompiledFn, String> {
    let arity = ir_func.max_dispatch_arity();
    if arity > cljrs_ir::MAX_NATIVE_ARITY {
        return Err(format!(
            "native arity {arity} exceeds {}",
            cljrs_ir::MAX_NATIVE_ARITY
        ));
    }

    let builder = new_jit_builder()?;

    let jit_module = JITModule::new(builder);
    let ptr_type = jit_module.isa().pointer_type();

    let mut compiler = new_compiler_from_module(jit_module, ptr_type)
        .map_err(|e| format!("new_compiler_from_module: {e:?}"))?;

    // `abi_param_count` includes the hidden trailing region parameter of
    // region-parameterised variants (the top-level function never has one,
    // but its `__rg` subfunction variants do).
    let param_count = ir_func.abi_param_count();

    let func_id: FuncId = compiler
        .declare_function(func_name, param_count)
        .map_err(|e| format!("declare_function: {e:?}"))?;

    // Declare and compile closure subfunctions into the same module (exactly
    // as AOT does), so `AllocClosure` codegen can resolve each arity's
    // function by name.  Closure values built from these pointers may outlive
    // the call — `rt_make_fn*` fires the closure-escape hook, which pins this
    // module's reclamation epoch (see `code_cache::pin_epoch`).
    declare_subfunctions(ir_func, &mut compiler)?;
    compile_subfunctions(ir_func, &mut compiler)?;

    compiler
        .compile_function_with_specs(ir_func, func_id, specs)
        .map_err(|e| format!("compile_function: {e:?}"))?;

    let code_size = compiler.last_code_size();

    let mut jit_module = compiler.into_inner_module();

    jit_module
        .finalize_definitions()
        .map_err(|e| format!("finalize_definitions: {e}"))?;

    let fn_ptr = jit_module.get_finalized_function(func_id) as *const ();

    Ok(CompiledFn {
        fn_ptr,
        module: jit_module,
        code_size,
    })
}

/// Compile an async *poll function* (`ir_func.is_async_poll_fn`, produced by
/// `cljrs_ir::lower::async_lower`) to native code, returning a pointer with the
/// state-machine ABI `extern "C" fn(*mut CljxStateMachine, *mut *const Value)
/// -> i32`.  Mirrors [`compile_jit`] but declares the fixed poll-fn signature.
/// Test-only: no runtime path compiles `^:async` state machines since fibers
/// replaced them (virtual-threads plan Phase 5).
#[cfg(test)]
pub(crate) fn compile_jit_poll(
    func_name: &str,
    ir_func: &IrFunction,
) -> Result<CompiledFn, String> {
    let builder = new_jit_builder()?;

    let jit_module = JITModule::new(builder);
    let ptr_type = jit_module.isa().pointer_type();
    let mut compiler = new_compiler_from_module(jit_module, ptr_type)
        .map_err(|e| format!("new_compiler_from_module: {e:?}"))?;

    let func_id: FuncId = compiler
        .declare_poll_function(func_name)
        .map_err(|e| format!("declare_poll_function: {e:?}"))?;

    declare_subfunctions(ir_func, &mut compiler)?;
    compile_subfunctions(ir_func, &mut compiler)?;

    compiler
        .compile_function(ir_func, func_id)
        .map_err(|e| format!("compile_function: {e:?}"))?;

    let code_size = compiler.last_code_size();
    let mut jit_module = compiler.into_inner_module();
    jit_module
        .finalize_definitions()
        .map_err(|e| format!("finalize_definitions: {e}"))?;
    let fn_ptr = jit_module.get_finalized_function(func_id) as *const ();

    Ok(CompiledFn {
        fn_ptr,
        module: jit_module,
        code_size,
    })
}

/// Recursively declare all closure subfunctions so they can reference each
/// other (mirrors `aot.rs::declare_subfunctions`).
fn declare_subfunctions<M: cranelift_module::Module>(
    ir_func: &IrFunction,
    compiler: &mut crate::codegen::Compiler<M>,
) -> Result<(), String> {
    for sub in &ir_func.subfunctions {
        let name = sub.name.as_deref().unwrap_or("__cljrs_anon");
        compiler
            .declare_function(name, sub.abi_param_count())
            .map_err(|e| format!("declare sub {name}: {e:?}"))?;
        declare_subfunctions(sub, compiler)?;
    }
    Ok(())
}

/// Recursively compile all closure subfunctions, innermost first (mirrors
/// `aot.rs::compile_subfunctions`).
fn compile_subfunctions<M: cranelift_module::Module>(
    ir_func: &IrFunction,
    compiler: &mut crate::codegen::Compiler<M>,
) -> Result<(), String> {
    for sub in &ir_func.subfunctions {
        compile_subfunctions(sub, compiler)?;
        let name = sub.name.as_deref().unwrap_or("__cljrs_anon");
        let func_id = compiler
            .declare_function(name, sub.abi_param_count())
            .map_err(|e| format!("redeclare sub {name}: {e:?}"))?;
        compiler
            .compile_function(sub, func_id)
            .map_err(|e| format!("compile sub {name}: {e:?}"))?;
    }
    Ok(())
}

// ── rt_abi symbol registration ────────────────────────────────────────────────

/// Register every `extern "C"` rt_abi bridge function with the JITBuilder.
fn register_rt_abi_symbols(builder: &mut JITBuilder) {
    // Helper: cast an `extern "C"` function pointer to *const u8.
    // All rt_abi functions are safe `extern "C"` fn; the cast is well-defined.
    macro_rules! sym {
        ($f:ident) => {
            (
                stringify!($f),
                rt_abi::$f as *const () as usize as *const u8,
            )
        };
    }

    #[rustfmt::skip]
    let symbols: &[(&str, *const u8)] = &[
        sym!(rt_safepoint),
        sym!(rt_frame_mark),
        sym!(rt_frame_return),
        sym!(rt_frame_recur),
        sym!(rt_error_pending),
        sym!(rt_error_flag_ptr),
        sym!(rt_native_frame_depth),
        sym!(rt_native_frame_cleanup),
        sym!(rt_async_fail),
        sym!(rt_const_nil),
        sym!(rt_const_true),
        sym!(rt_const_false),
        sym!(rt_const_long),
        sym!(rt_const_double),
        sym!(rt_const_char),
        sym!(rt_const_string),
        sym!(rt_const_keyword),
        sym!(rt_const_symbol),
        sym!(rt_const_regex),
        sym!(rt_const_ratio),
        sym!(rt_const_bigdecimal),
        sym!(rt_truthiness),
        sym!(rt_add),
        sym!(rt_sub),
        sym!(rt_mul),
        sym!(rt_unchecked_add),
        sym!(rt_unchecked_sub),
        sym!(rt_unchecked_mul),
        sym!(rt_overflow_error),
        sym!(rt_alength),
        sym!(rt_aget_long),
        sym!(rt_aget_double),
        sym!(rt_aset_long),
        sym!(rt_aset_double),
        sym!(rt_aget),
        sym!(rt_aset),
        sym!(rt_div),
        sym!(rt_rem),
        sym!(rt_mod),
        sym!(rt_eq),
        sym!(rt_case_eq),
        sym!(rt_lt),
        sym!(rt_gt),
        sym!(rt_lte),
        sym!(rt_gte),
        sym!(rt_alloc_vector),
        sym!(rt_alloc_map),
        sym!(rt_alloc_set),
        sym!(rt_alloc_list),
        sym!(rt_alloc_cons),
        sym!(rt_get),
        sym!(rt_count),
        sym!(rt_count_filter),
        sym!(rt_into_filter),
        sym!(rt_into_mapcat),
        sym!(rt_into_map),
        sym!(rt_first),
        sym!(rt_rest),
        sym!(rt_next),
        sym!(rt_assoc),
        sym!(rt_conj),
        sym!(rt_call),
        sym!(rt_deref),
        sym!(rt_println),
        sym!(rt_pr),
        sym!(rt_is_nil),
        sym!(rt_is_vector),
        sym!(rt_is_map),
        sym!(rt_is_seq),
        sym!(rt_identical),
        sym!(rt_str),
        sym!(rt_load_global),
        sym!(rt_def_var),
        sym!(rt_make_fn),
        sym!(rt_make_fn_variadic),
        sym!(rt_make_fn_multi),
        sym!(rt_throw),
        sym!(rt_try),
        sym!(rt_dissoc),
        sym!(rt_disj),
        sym!(rt_nth),
        sym!(rt_nth_strict),
        sym!(rt_kwargs_map),
        sym!(rt_contains),
        sym!(rt_seq),
        sym!(rt_lazy_seq),
        sym!(rt_transient),
        sym!(rt_assoc_bang),
        sym!(rt_conj_bang),
        sym!(rt_persistent_bang),
        sym!(rt_atom_reset),
        sym!(rt_atom_swap),
        sym!(rt_apply),
        sym!(rt_set_bang),
        sym!(rt_with_bindings),
        sym!(rt_load_var),
        sym!(rt_reduce2),
        sym!(rt_reduce3),
        sym!(rt_map),
        sym!(rt_filter),
        sym!(rt_mapv),
        sym!(rt_filterv),
        sym!(rt_some),
        sym!(rt_every),
        sym!(rt_into),
        sym!(rt_into3),
        sym!(rt_group_by),
        sym!(rt_partition2),
        sym!(rt_partition3),
        sym!(rt_partition4),
        sym!(rt_frequencies),
        sym!(rt_keep),
        sym!(rt_remove),
        sym!(rt_map_indexed),
        sym!(rt_zipmap),
        sym!(rt_juxt),
        sym!(rt_comp),
        sym!(rt_partial),
        sym!(rt_complement),
        sym!(rt_concat),
        sym!(rt_range1),
        sym!(rt_range2),
        sym!(rt_range3),
        sym!(rt_take),
        sym!(rt_drop),
        sym!(rt_reverse),
        sym!(rt_sort),
        sym!(rt_sort_by),
        sym!(rt_keys),
        sym!(rt_vals),
        sym!(rt_merge),
        sym!(rt_update),
        sym!(rt_get_in),
        sym!(rt_assoc_in),
        sym!(rt_is_number),
        sym!(rt_is_string),
        sym!(rt_is_keyword),
        sym!(rt_is_symbol),
        sym!(rt_is_bool),
        sym!(rt_is_int),
        sym!(rt_prn),
        sym!(rt_print),
        sym!(rt_atom),
        sym!(rt_str_n),
        sym!(rt_println_n),
        sym!(rt_with_out_str),
        sym!(rt_peek),
        sym!(rt_pop),
        sym!(rt_vec),
        sym!(rt_mapcat),
        sym!(rt_is_empty),
        sym!(rt_repeatedly),
        sym!(rt_region_start),
        sym!(rt_region_end),
        sym!(rt_region_alloc_vector),
        sym!(rt_region_alloc_map),
        sym!(rt_region_alloc_set),
        sym!(rt_region_alloc_list),
        sym!(rt_region_alloc_cons),
        // Specialization & inline caches (Phase 10.6)
        sym!(rt_value_tag),
        sym!(rt_unbox_long),
        sym!(rt_unbox_double),
        sym!(rt_box_bool),
        sym!(rt_gas_charge),
        sym!(rt_deopt),
        sym!(rt_kw_ic_fill),
        sym!(rt_call_ic),
        sym!(rt_load_global_versioned_ic),
        // Async state machine (Phase H)
        sym!(rt_sm_state),
        sym!(rt_sm_set_state),
        sym!(rt_state_store),
        sym!(rt_state_load),
        sym!(rt_async_register),
        sym!(rt_async_poll_ready),
        sym!(rt_async_take_result),
        sym!(rt_async_set_result),
    ];

    builder.symbols(symbols.iter().map(|&(n, p)| (n, p)));
}

#[cfg(test)]
mod async_poll_tests {
    use super::*;
    use cljrs_async::state_machine::{CljxStateMachine, POLL_PENDING, POLL_READY};
    use cljrs_ir::{Block, Const, Inst, KnownFn, Terminator};
    use cljrs_value::Value;
    use std::sync::Arc;

    #[test]
    fn poll_errors_preserve_their_kind_clean_regions_and_do_not_poison_later_calls() {
        use cljrs_async::state_machine::CompiledAsyncTask;
        use cljrs_runtime::env::{env::Env, error::EvalError};
        use cljrs_value::{Arity, NativeFn, ValueError};

        std::thread::Builder::new().stack_size(16 * 1024 * 1024).spawn(|| {
            let runtime = cljrs_runtime::Runtime::builder().build().unwrap();
            let globals = runtime.globals().clone();
            let side_effects = std::rc::Rc::new(std::cell::Cell::new(0));
            let counter = side_effects.clone();
            globals.intern("user", "after-error".into(), Value::NativeFunction(cljrs_gc::GcPtr::new(
                NativeFn::with_closure("after-error", Arity::Fixed(0), move |_| {
                    counter.set(counter.get() + 1);
                    Ok(Value::Long(0))
                }))));
            let mut ir = IrFunction::new(Some("review_poll".into()), None);
            ir.is_async_poll_fn = true;
            let block = ir.fresh_block();
            ir.async_resume_blocks.push(block);
            let fail = ir.fresh_var();
            let after = ir.fresh_var();
            let region = ir.fresh_var();
            let result = ir.fresh_var();
            let ignored = ir.fresh_var();
            let one = ir.fresh_var();
            let sum = ir.fresh_var();
            ir.blocks.push(Block {
                id: block, phis: vec![],
                insts: vec![
                    Inst::LoadGlobal(fail, "user".into(), "review-fail".into()),
                    Inst::LoadGlobal(after, "user".into(), "after-error".into()),
                    Inst::RegionStart(region),
                    Inst::Call(result, fail, vec![]),
                    Inst::Call(ignored, after, vec![]),
                    Inst::Const(one, Const::Long(1)),
                    Inst::CallKnown(sum, KnownFn::Add, vec![result, one]),
                    Inst::RegionEnd(region),
                ], terminator: Terminator::Return(sum),
            });
            let compiled = compile_jit_poll("review_poll", &ir).unwrap();
            let poll = unsafe { std::mem::transmute::<*const (), cljrs_async::state_machine::PollFn>(compiled.fn_ptr) };
            let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
            let local = tokio::task::LocalSet::new();
            for kind in 0..4 {
                globals.intern("user", "review-fail".into(), Value::NativeFunction(cljrs_gc::GcPtr::new(
                    NativeFn::with_closure("review-fail", Arity::Fixed(0), move |_| match kind {
                        0 => Err(ValueError::Thrown(Value::string("original failure"))),
                        1 => Err(ValueError::GasExhausted),
                        3 => Err(ValueError::Cancelled),
                        _ => Err(ValueError::MemoryLimitExceeded(cljrs_gc::MemoryLimitExceeded {
                            class: cljrs_gc::MemoryClass::GcHeap, requested: 1, committed: 2, hard_limit: 1,
                        })),
                    }))));
                let outer = crate::rt_abi::rt_region_start();
                let depth = crate::rt_abi::rt_native_frame_depth();
                let gc_depth = cljrs_gc::region::region_stack_depth();
                let mut sm = CljxStateMachine::new(poll, 0, vec![]);
                sm.pending = Value::string("stale awaited value");
                sm.eval_ctx = Some((globals.clone(), "user".into()));
                let error = local.block_on(&rt, CompiledAsyncTask::new(sm)).unwrap_err();
                match kind {
                    0 => assert!(matches!(error, EvalError::Thrown(value) if value == Value::string("original failure"))),
                    1 => assert!(matches!(error, EvalError::GasExhausted)),
                    3 => assert!(matches!(error, EvalError::Cancelled)),
                    _ => assert!(matches!(error, EvalError::MemoryLimitExceeded(_))),
                }
                assert_eq!(side_effects.get(), 0, "ran a call after a failed native call");
                assert_eq!(crate::rt_abi::rt_native_frame_depth(), depth);
                assert_eq!(cljrs_gc::region::region_stack_depth(), gc_depth);
                crate::rt_abi::rt_region_end(outer);
                assert_eq!(crate::rt_abi::rt_error_pending(), 0);
                assert_eq!(crate::rt_abi::rt_safepoint(), 1);
                let fresh = Value::string("fresh failure");
                unsafe { crate::rt_abi::rt_throw(&fresh); }
                assert_eq!(crate::rt_abi::take_pending_exception_value(), Some(fresh));
                cljrs_runtime::env::gc_roots::force_collect(&Env::new(globals.clone(), "user"));
            }
            {
                let _gas = cljrs_runtime::env::gas::GasGuard::install(
                    cljrs_runtime::env::gas::GasMeter::new(0));
                let mut sm = CljxStateMachine::new(poll, 0, vec![]);
                sm.eval_ctx = Some((globals.clone(), "user".into()));
                assert!(matches!(local.block_on(&rt, CompiledAsyncTask::new(sm)), Err(EvalError::GasExhausted)));
            }
            assert_eq!(crate::rt_abi::rt_error_pending(), 0);
            unsafe {
                crate::rt_abi::rt_throw(&Value::Long(1));
                crate::rt_abi::rt_throw(&Value::Long(2));
            }
            assert_eq!(crate::rt_abi::take_pending_exception_value(), Some(Value::Long(2)));
        }).unwrap().join().unwrap();
    }

    #[test]
    fn failed_await_exits_close_regions_opened_by_the_poll() {
        use cljrs_async::state_machine::CompiledAsyncTask;
        use cljrs_runtime::env::error::EvalError;
        use cljrs_value::FutureState;

        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                let mut ir = IrFunction::new(Some("review_await_region".into()), None);
                ir.is_async_poll_fn = true;
                let block = ir.fresh_block();
                ir.async_resume_blocks.push(block);
                let region = ir.fresh_var();
                let awaited = ir.fresh_var();
                ir.blocks.push(Block {
                    id: block,
                    phis: vec![],
                    insts: vec![
                        Inst::RegionStart(region),
                        Inst::AsyncResume {
                            dst: awaited,
                            kind: cljrs_ir::SuspendKind::Await,
                        },
                        Inst::RegionEnd(region),
                    ],
                    terminator: Terminator::Return(awaited),
                });
                let compiled = compile_jit_poll("review_await_region", &ir).unwrap();
                let poll = unsafe {
                    std::mem::transmute::<*const (), cljrs_async::state_machine::PollFn>(
                        compiled.fn_ptr,
                    )
                };
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap();
                let local = tokio::task::LocalSet::new();
                for state in [
                    FutureState::Failed(Value::string("awaited failure")),
                    FutureState::GasExhausted,
                    FutureState::Interrupted,
                ] {
                    let future = cljrs_value::CljxFuture::new();
                    *future.state.lock().unwrap() = state;
                    let outer = crate::rt_abi::rt_region_start();
                    let depth = crate::rt_abi::rt_native_frame_depth();
                    let gc_depth = cljrs_gc::region::region_stack_depth();
                    let mut sm = CljxStateMachine::new(poll, 0, vec![]);
                    sm.pending = Value::Future(cljrs_gc::GcPtr::new(future));
                    let error = local.block_on(&rt, CompiledAsyncTask::new(sm)).unwrap_err();
                    assert!(
                        matches!(
                            error,
                            EvalError::Thrown(_) | EvalError::GasExhausted | EvalError::Cancelled
                        ),
                        "{error:?}"
                    );
                    assert_eq!(crate::rt_abi::rt_native_frame_depth(), depth, "{error:?}");
                    assert_eq!(
                        cljrs_gc::region::region_stack_depth(),
                        gc_depth,
                        "{error:?}"
                    );
                    crate::rt_abi::rt_region_end(outer);
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// Build the IR for `(defn ^:async f [x] (+ (await x) 1))`.
    fn build_async_ir() -> IrFunction {
        let mut f = IrFunction::new(Some(Arc::from("await_plus_one")), None);
        f.is_async = true;
        let v_x = f.fresh_var();
        f.params.push((Arc::from("x"), v_x));
        let v_one = f.fresh_var();
        let v_res = f.fresh_var();
        let v_sum = f.fresh_var();
        let entry = f.fresh_block();
        f.blocks.push(Block {
            id: entry,
            phis: vec![],
            insts: vec![
                Inst::Const(v_one, Const::Long(1)),
                Inst::Await {
                    src: v_x,
                    dst: v_res,
                },
                // v_one is defined before the await and used after it, so it
                // must be spilled across the suspend.
                Inst::CallKnown(v_sum, KnownFn::Add, vec![v_res, v_one]),
            ],
            terminator: Terminator::Return(v_sum),
        });
        f
    }

    /// End-to-end: lower an async fn, JIT-compile its poll function, and drive
    /// the native state machine directly through one suspend/resume cycle.
    #[test]
    fn compiled_poll_fn_awaits_and_returns() {
        let _mutator = cljrs_gc::register_mutator();

        let ir = build_async_ir();
        let low = cljrs_ir::lower::lower_async(&ir).expect("async lowering");
        let cf = compile_jit_poll("await_plus_one__poll", &low.poll_fn).expect("compile poll fn");

        // SAFETY: `compile_jit_poll` declared the poll-fn ABI for this symbol.
        let poll: extern "C" fn(*mut CljxStateMachine) -> i32 =
            unsafe { std::mem::transmute(cf.fn_ptr) };

        // Awaiting a plain Long is the identity (ready on first resume).
        let mut sm = CljxStateMachine::new(poll, low.n_slots, vec![Value::Long(41)]);
        let smp: *mut CljxStateMachine = &mut sm;

        // First poll: state 0 runs the prologue, registers the await, suspends.
        let c0 = poll(smp);
        assert_eq!(
            c0, POLL_PENDING,
            "first poll registers the await and suspends"
        );

        // Second poll: state 1 resolves the (immediately-ready) value, computes
        // (+ 41 1), and completes.  The result is returned in-band via `pending`.
        let c1 = poll(smp);
        assert_eq!(c1, POLL_READY, "second poll resolves and completes");
        assert!(
            matches!(sm.pending, Value::Long(42)),
            "expected 42, got {:?}",
            sm.pending
        );

        // Keep the module (and its executable memory) alive until here.
        drop(cf);
    }
}
