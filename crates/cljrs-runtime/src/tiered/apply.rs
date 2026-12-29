//! Extended apply routines, tries IR evaluation and falls back to tree-walking.
use std::borrow::Cow;
use std::sync::Arc;

use crate::env::env::Env;
use crate::env::error::EvalResult;
use crate::interp::apply::select_arity;
use cljrs_gc::GcPtr;
use cljrs_value::{CljxFn, Value};

static EAGER_LOWER_FORCED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Force eager IR lowering to be enabled for all threads, regardless of
/// the `CLJRS_EAGER_LOWER` environment variable.
pub fn force_eager_lowering() {
    EAGER_LOWER_FORCED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Whether eager IR lowering at function definition time is enabled.
///
/// Eager lowering calls the Clojure compiler for every `fn*` definition,
/// which is expensive.  Disabled by default; set `CLJRS_EAGER_LOWER=1` to
/// enable.  (Or set `CLJRS_NO_IR=1` to disable all IR functionality.)
pub(crate) fn eager_lower_enabled() -> bool {
    // Read once: this runs every time a fn value is created, and `getenv`
    // scans the whole environment block.
    static NO_IR: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var("CLJRS_NO_IR").is_ok());
    static EAGER: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var("CLJRS_EAGER_LOWER").is_ok());
    if *NO_IR {
        return false;
    }
    if EAGER_LOWER_FORCED.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    *EAGER
}

pub fn call_cljrs_fn(f: &CljxFn, args: &[Value], caller_env: &mut Env) -> EvalResult {
    match try_compiled(f, Cow::Borrowed(args), false, caller_env) {
        Ok(result) => result,
        Err(args) => crate::interp::apply::call_cljrs_fn(f, &args, caller_env),
    }
}

/// [`call_cljrs_fn`] taking ownership of `args`.
/// The tree walker and cached IR interpreter can release argument roots
/// after importing them into their own frames.
pub fn call_cljrs_fn_owned(f: &CljxFn, args: Vec<Value>, caller_env: &mut Env) -> EvalResult {
    match try_compiled(f, Cow::Owned(args), false, caller_env) {
        Ok(result) => result,
        Err(args) => crate::interp::apply::call_cljrs_fn_owned(f, args.into_owned(), caller_env),
    }
}

/// Call `f`'s variadic arity with `args` as `(fixed…, rest)`: every tier binds
/// the last value as the rest parameter without realizing it.
pub fn call_cljrs_fn_packed(f: &CljxFn, args: Vec<Value>, caller_env: &mut Env) -> EvalResult {
    match try_compiled(f, Cow::Owned(args), true, caller_env) {
        Ok(result) => result,
        Err(args) => crate::interp::apply::call_cljrs_fn_packed(f, args.into_owned(), caller_env),
    }
}

/// Dispatch to an available compiled tier, or return the arguments for tree walking.
fn try_compiled<'a>(
    f: &CljxFn,
    args: Cow<'a, [Value]>,
    packed: bool,
    caller_env: &mut Env,
) -> Result<EvalResult, Cow<'a, [Value]>> {
    let args_root = crate::env::gc_roots::root_values(&args);
    let selected = if packed {
        crate::interp::apply::variadic_arity(f)
    } else {
        select_arity(f, args.len())
    };
    let arity = match selected {
        Ok(arity) => arity,
        Err(e) => return Ok(Err(e)),
    };

    if !f.is_macro {
        let arity_id = arity.ir_arity_id;

        // 1. JIT-native: fastest path — skip interpreter entirely.  Only
        //    `ExecutionMode::Tiered` reaches native code; `TieredNoJit` stops
        //    at Tier 1 even when a JIT backend is linked in.
        if caller_env.globals.tier_state().jit_enabled()
            && let Some((fn_ptr, epoch)) = caller_env.globals.jit().get_native_fn(arity_id)
        {
            return Ok(call_jit_native(
                f, fn_ptr, epoch, arity, &args, packed, caller_env,
            ));
        }

        // 2. IR interpreter (also bumps invocation counter).
        if let Some((ir, liveness)) = prepare_ir(f, arity, &args, caller_env) {
            if liveness.is_some() {
                drop(args_root);
                return Ok(execute_ir(
                    f,
                    arity,
                    &ir,
                    args,
                    packed,
                    caller_env,
                    liveness.as_deref(),
                ));
            }
            return Ok(execute_ir(
                f,
                arity,
                &ir,
                Cow::Borrowed(&args),
                packed,
                caller_env,
                None,
            ));
        }

        // 3. No IR yet — count the tree-walked call; crossing the warm
        //    threshold requests background lowering (Phase 10.7).
        maybe_request_lowering(f, arity_id, caller_env);
    }
    Err(args)
}

// Thread-local guard to prevent recursive IR lowering.
// When we're inside a lowering call (which invokes the Clojure compiler),
// we must not try to lower functions called by the compiler itself.
thread_local! {
    pub static IR_LOWERING_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
cljrs_gc::mutator_slot!("cljrs-runtime/IR_LOWERING_ACTIVE", cell IR_LOWERING_ACTIVE: bool);

/// Select and profile an IR interpreter call. The IR must already be cached,
/// either published by the background
/// lowering worker once the function crossed the warm threshold (Phase 10.7),
/// eagerly lowered at definition time (`CLJRS_EAGER_LOWER`), or loaded from a
/// pre-built bundle.
fn prepare_ir(
    f: &CljxFn,
    arity: &cljrs_value::CljxFnArity,
    args: &[Value],
    caller_env: &mut Env,
) -> Option<crate::tiered::ir_cache::AnalyzedIr> {
    let arity_id = arity.ir_arity_id;

    // Cross-defn invalidation: if a defn this arity's lowering specialized
    // against was rebound, the cached IR was dropped and the arity marked
    // for re-lowering — request a background re-lower (one relaxed atomic
    // load on the fast path).  The mark is only *peeked* here; the lowering
    // worker consumes it, so a mark can never be lost between the worker
    // publishing IR and validating it against concurrent rebinds.
    // `lower_queued` (cleared when the rebind dropped the JitEntry)
    // deduplicates the request across calls.
    if crate::tiered::defn_registry::relower_pending()
        && crate::tiered::defn_registry::relower_marked(arity_id)
        && !IR_LOWERING_ACTIVE.get()
        && !caller_env.globals.jit().lower_queued(arity_id)
    {
        request_background_lower(f, caller_env);
    }

    // Only use IR if already cached.
    let (ir_func, liveness) = caller_env.globals.ir_cache().get_with_liveness(arity_id)?;

    // Async IR functions fall back to tree-walking.
    if ir_func.is_async {
        return None;
    }

    // Bump invocation counter and the argument-type profile (drives
    // specialized compilation, Phase 10.6); enqueue JIT compilation when
    // hot.  Variadic arities profile only the fixed prefix — the rest-list
    // parameter is synthesized and must never be specialized.
    let profile_args = if arity.rest_param.is_some() {
        &args[..arity.params.len().min(args.len())]
    } else {
        args
    };
    caller_env
        .globals
        .jit()
        .record_call(arity_id, Arc::clone(&ir_func), profile_args);

    Some((ir_func, liveness))
}

/// Whether all IR functionality is disabled (`CLJRS_NO_IR`).  Cached: the
/// warm path checks this on every tree-walked call.
fn no_ir() -> bool {
    static NO_IR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *NO_IR.get_or_init(|| std::env::var("CLJRS_NO_IR").is_ok())
}

/// Tier-0 warm-up accounting (Phase 10.7).
///
/// Counts a tree-walked call to `arity_id`; when the function gets warm
/// (`jit_state::ir_threshold`, default 50) its arity bodies are macro-expanded
/// here on the calling thread (macros need the interpreter) and shipped to
/// the background lowering worker.  Once the worker publishes the IR, step 2
/// of `call_cljrs_fn` takes over and the JIT pipeline proceeds as before.
fn maybe_request_lowering(f: &CljxFn, arity_id: u64, caller_env: &mut Env) {
    // Cheap gates first; all of these make the arity permanently
    // un-lowerable (or expansion unsafe), so skip before touching counters.
    //
    // - Inside a lowering/expansion already: don't recurse.
    // - Async fns: the IR interpreter refuses them, so
    //   lowering would be wasted work.
    // - Capturing closures: lowering cannot see captures (every reference
    //   would mis-resolve as a global), same restriction as eager lowering.
    // - Bootstrap-era fns (defined before the compiler was ready): never
    //   lowered under eager lowering either; they stay at tree-walk.
    // Named anonymous functions (`(fn g [] g)`) rely on self_ptr for pointer
    // identity.  Background lowering would resolve the self-name via
    // LoadGlobal which fails when no global var exists for that name.  Only
    // allow lowering if the function either has no name or its name is
    // already a top-level var in the defining namespace (i.e. it came from
    // `defn`).
    let named_without_global = f.name.as_deref().is_some_and(|n| {
        caller_env
            .globals
            .lookup_var_in_ns(&f.defining_ns, n)
            .is_none()
    });

    if IR_LOWERING_ACTIVE.get()
        || f.is_async
        || !f.closed_over_names.is_empty()
        || named_without_global
        || caller_env.globals.jit().is_bootstrap_arity(arity_id)
        || no_ir()
        || !caller_env.globals.ir_enabled()
    {
        return;
    }

    if !caller_env.globals.jit().record_interp_call(arity_id) {
        return;
    }

    // Threshold crossed.  Shipped (builtin-source) namespaces — clojure.test,
    // clojure.string, the compiler namespaces, … — keep their historical
    // behavior and are never background-lowered: like the bootstrap, they
    // only ever reached the IR tiers under opt-in eager lowering, and some
    // of their patterns are known to miscompile (TODO.md Phase 10.7 notes).
    // Pin the queued flag so this is a one-time check per arity.
    if caller_env.globals.builtin_source(&f.defining_ns).is_some() {
        caller_env.globals.jit().mark_lower_queued(arity_id);
        return;
    }

    // A previous lowering attempt may have marked this arity Unsupported
    // (e.g. an eager-lowering failure); pin the queued flag so the per-call
    // gates above stay the steady-state cost.
    if !caller_env.globals.ir_cache().should_attempt(arity_id) {
        caller_env.globals.jit().mark_lower_queued(arity_id);
        return;
    }

    request_background_lower(f, caller_env);
}

/// Snapshot `f` (macro-expanding every arity body on this thread) and enqueue
/// it for background lowering.  On acceptance, marks every arity of `f` as
/// queued; a full queue leaves the flags unset so a later call retries.
fn request_background_lower(f: &CljxFn, caller_env: &mut Env) {
    // Macro-expand using the defining namespace so that ::kw auto-keywords
    // inside the function body resolve relative to where the function was
    // defined, not where it happens to be called from.  Clojure resolves ::kw
    // at read/compile time using the definer's namespace; we do it here at the
    // first macro-expansion triggered by background lowering.
    let saved_ns = caller_env.current_ns.clone();
    caller_env.current_ns = f.defining_ns.clone();

    let arities: Vec<crate::tiered::lower_worker::LowerArityRequest> = f
        .arities
        .iter()
        .map(|a| crate::tiered::lower_worker::LowerArityRequest {
            arity_id: a.ir_arity_id,
            params: a.params.clone(),
            rest_param: a.rest_param.clone(),
            destructure_params: a.destructure_params.clone(),
            destructure_rest: a.destructure_rest.clone(),
            expanded_body: crate::tiered::lower::macroexpand_body(
                &a.body,
                caller_env,
                &crate::tiered::lower::arity_locals(
                    f.name.as_deref(),
                    &a.params,
                    a.rest_param.as_ref(),
                    &a.destructure_params,
                    a.destructure_rest.as_ref(),
                ),
            ),
            param_hints: a.param_hints.clone(),
        })
        .collect();

    // The defining namespace's bindings are read here, on the mutator thread:
    // the worker sees only plain data.
    let core_shadows = crate::tiered::lower::core_shadows_for(&caller_env.globals, &f.defining_ns);

    caller_env.current_ns = saved_ns;
    let arity_ids: Vec<u64> = arities.iter().map(|a| a.arity_id).collect();

    let registration_generation = f
        .name
        .as_deref()
        .and_then(|name| current_binding_generation(f, name, caller_env));

    let accepted =
        crate::tiered::lower_worker::enqueue(crate::tiered::lower_worker::LowerRequest {
            tiers: caller_env.globals.tiers().handle(),
            name: f.name.clone(),
            ns: f.defining_ns.clone(),
            is_async: f.is_async,
            core_shadows,
            registration_generation,
            arities,
        });
    if accepted {
        for id in arity_ids {
            caller_env.globals.jit().mark_lower_queued(id);
        }
    }
}

/// If `f` is the current root binding of its var `defining_ns/name`, return
/// the cross-defn registry's binding generation for that name; otherwise
/// `None`.
///
/// A retained old fn (`(def old leaf)` then `(defn leaf …)`) keeps its name
/// and namespace, so without this check warming it up would publish the old
/// body as the implementation of the *current* `leaf`, and later consumers
/// would inline it (issue #505).
///
/// The generation is sampled *before* the binding is checked: a rebind
/// landing in between bumps it, so the worker's
/// `register_defn_if_current` rejects the stale registration.
fn current_binding_generation(f: &CljxFn, name: &str, caller_env: &Env) -> Option<u64> {
    // The rebind hook is what bumps generations; it must be live before we
    // sample one, or a rebind racing this call would go unnoticed.
    crate::tiered::defn_registry::install_invalidation_hook();
    let generation = crate::tiered::defn_registry::binding_generation(&f.defining_ns, name);
    let var = caller_env.globals.lookup_var(&f.defining_ns, name)?;
    let Some(Value::Fn(bound)) = var.get().deref() else {
        return None;
    };
    let bound = bound.get();
    // Arity ids are process-unique per `fn*` evaluation, so they identify the
    // function (copies such as `with-meta` share them, and share the body).
    let same = bound.arities.len() == f.arities.len()
        && bound
            .arities
            .iter()
            .zip(f.arities.iter())
            .all(|(a, b)| a.ir_arity_id == b.ir_arity_id);
    same.then_some(generation)
}

/// Execute an IR function with the given arguments.
fn execute_ir(
    f: &CljxFn,
    arity: &cljrs_value::CljxFnArity,
    ir_func: &cljrs_ir::IrFunction,
    args: Cow<'_, [Value]>,
    packed: bool,
    caller_env: &mut Env,
    liveness: Option<&cljrs_ir::liveness::Liveness>,
) -> EvalResult {
    let args_root = crate::env::gc_roots::root_values(&args);
    let jit_enabled = caller_env.globals.tier_state().jit_enabled();
    let handoff = liveness.is_some() && !jit_enabled && matches!(args, Cow::Owned(_));
    let retirement = liveness.map(|liveness| crate::tiered::ir_interp::CallRetirement {
        liveness,
        setup_frame: cljrs_gc::push_alloc_frame(),
        handoff,
    });
    let _caller_root = crate::env::gc_roots::push_env_root(caller_env);
    let mut env = Env::with_closure(caller_env.globals.clone(), &f.defining_ns, f);

    env.push_frame();

    // Self-reference BEFORE the params, so a parameter sharing the function's
    // own name shadows it rather than being overwritten by it. See the same
    // ordering in interp::apply.
    if let Some(ref name) = f.name {
        let self_val = if let Some(ref p) = f.self_ptr {
            Value::Fn(p.clone())
        } else {
            Value::Fn(GcPtr::new(f.clone()))
        };
        env.bind(name.clone(), self_val);
    }

    // Bind the named params into the env so LoadLocal can find them.  The
    // destructuring patterns are deliberately *not* expanded here: the lowered
    // prologue binds those names as IR registers, and re-binding them in the
    // env would evaluate every `:or` default a second time (destructuring
    // defaults are eager, so a side-effecting one would fire twice per call).
    if liveness.is_none() {
        crate::interp::apply::bind_fn_params_positional_packed(arity, &args, packed, &mut env)?;
    }

    // Build IR args: positional params map 1:1, but the rest param (if any)
    // must receive a list of the remaining args, not individual values.
    let ir_args = if arity.rest_param.is_some() && !packed {
        let n = arity.params.len().min(args.len());
        let mut ir_args = args[..n].to_vec();
        ir_args.push(crate::interp::apply::pack_rest(&args[n..]));
        drop(args_root);
        drop(args);
        ir_args
    } else {
        drop(args_root);
        args.into_owned()
    };

    if let Some(liveness) = liveness {
        // LoadLocal reads named bindings outside SSA, including from a
        // region subfunction that shares this environment.
        for (name, value) in arity.params.iter().chain(&arity.rest_param).zip(&ir_args) {
            if liveness.local_reads.contains(name) {
                env.bind(name.clone(), value.clone());
            }
        }
    }
    let _env_root = crate::env::gc_roots::push_env_root(&env);
    let _context = crate::env::callback::scoped_eval_context(&env);

    let result = crate::tiered::ir_interp::interpret_cached_ir(
        ir_func,
        ir_args,
        &caller_env.globals,
        &f.defining_ns,
        &mut env,
        jit_enabled.then_some(arity.ir_arity_id),
        retirement,
    );
    if liveness.is_some() {
        match &result {
            // A result may refer to a setup allocation such as a variadic
            // argument list. Preserve the legacy return contract for calls
            // without an owned handoff.
            Ok(value) if !handoff => cljrs_gc::retain_in_alloc_frame(value),
            // A throw can unwind through callbacks before reaching its catch.
            Err(crate::env::error::EvalError::Thrown(value)) => {
                cljrs_gc::retain_in_alloc_frame(value);
            }
            _ => {}
        }
    }
    result
}

/// Invoke a JIT-compiled native function.
///
/// Roots the caller env and the argument slice on the GC shadow stack before
/// entering native code, so GC safepoints inside the JIT frame can find them.
///
/// For a variadic arity the compiled function's signature is
/// `(fixed…, rest_list)` — the IR lowers the rest parameter to a single value
/// that receives a list of the trailing arguments.  We therefore pack the
/// trailing args into a list here, exactly as [`execute_ir`] does for the IR
/// interpreter, so the native call receives the `arity.params.len() + 1`
/// arguments it was compiled for instead of the raw call argument count.
fn call_jit_native(
    f: &CljxFn,
    fn_ptr: *const (),
    epoch: u64,
    arity: &cljrs_value::CljxFnArity,
    args: &[Value],
    packed: bool,
    caller_env: &mut Env,
) -> EvalResult {
    // Register this native frame's code epoch so code unloading cannot free the
    // backing module while it executes.  Pushed *before* entering native code
    // and *before* any safepoint can occur, and popped on return/unwind.
    let _jit_frame = crate::tiered::jit_state::push_jit_frame(epoch);
    // Register the caller env so its GcPtrs survive any GC triggered inside
    // the JIT frame (at rt_safepoint calls).
    let _caller_root = crate::env::gc_roots::push_env_root(caller_env);

    // Native code resolves globals (rt_load_global) and calls function values
    // (rt_call, the HOF bridges) through rt_abi, which dispatches via the
    // thread-local eval context — exactly as `execute_ir` pushes one for the
    // Tier-1 interpreter.  Without it every such bridge fails and silently
    // yields nil.
    let _eval_ctx = crate::env::callback::install_eval_context_guard(
        caller_env.globals.clone(),
        f.defining_ns.clone(),
    );

    // Build the argument list the native code expects.  Fixed arities pass args
    // through unchanged; variadic arities pack the trailing args into the rest
    // list so the native arg count matches the compiled signature.
    let call_args: Vec<Value> = if arity.rest_param.is_some() && !packed {
        let split = arity.params.len().min(args.len());
        let mut v = args[..split].to_vec();
        v.push(crate::interp::apply::pack_rest(&args[split..]));
        v
    } else {
        args.to_vec()
    };

    // Register the (owned) arg values on the shadow stack — including the freshly
    // built rest list — so they survive any GC triggered inside the JIT frame.
    let _arg_roots = crate::env::gc_roots::root_values(&call_args);
    // Track all allocations made inside the JIT frame.
    let _alloc_frame = cljrs_gc::push_alloc_frame();

    // Pass raw pointers to the args.  These are valid for the duration of this
    // call because `call_args` outlives the call and `_arg_roots` roots the
    // underlying Values.
    let arg_ptrs: Vec<*const Value> = call_args.iter().map(|v| v as *const Value).collect();

    // SAFETY: fn_ptr was produced by Cranelift JIT with SystemV ABI and the
    // correct number of *const Value params; all arg pointers are live.
    let result_ptr = unsafe { crate::tiered::jit_state::dispatch_jit_call(fn_ptr, &arg_ptrs) };

    // Deoptimization (Phase 10.6): a specialized compilation whose entry
    // type guard failed returns the deopt sentinel.  Guards run before any
    // side effect, so re-executing the whole call at Tier 1 is sound.  The
    // failure is counted; repeated violations discard the specialization
    // (record_deopt), after which dispatch returns to Tier 1 until a generic
    // recompile is published.
    if caller_env.globals.jit().is_deopt_result(result_ptr) {
        caller_env.globals.jit().record_deopt(arity.ir_arity_id);
        if let Some((ir, liveness)) = caller_env
            .globals
            .ir_cache()
            .get_with_liveness(arity.ir_arity_id)
        {
            return execute_ir(
                f,
                arity,
                &ir,
                Cow::Borrowed(args),
                packed,
                caller_env,
                liveness.as_deref(),
            );
        }
        if packed {
            return crate::interp::apply::call_cljrs_fn_packed(f, args.to_vec(), caller_env);
        }
        return crate::interp::apply::call_cljrs_fn(f, args, caller_env);
    }

    // SAFETY: result_ptr was returned by rt_abi; it points to a live Value
    // in ALLOC_ROOTS.  Clone it before the alloc frame drops.
    let result = unsafe { (*result_ptr).clone() };

    let gas_exhausted = crate::env::gas::is_exhausted();

    // An uncaught `(throw …)` inside native code stashes the thrown value in a
    // thread-local and returns the nil sentinel.  Surface it as an error here
    // (while the alloc frame still roots it), exactly as Tier-1 would have
    // propagated it — and so a stale slot cannot misfire a later `rt_try`.
    let pending_exception = caller_env.globals.jit().take_pending_exception();
    let resource_error = caller_env.globals.jit().take_pending_resource_error();
    if let Some(error) = resource_error {
        return Err(crate::env::error::value_error_to_eval_error(error));
    }
    if gas_exhausted {
        return Err(crate::env::error::EvalError::GasExhausted);
    }
    // A memory fault raised inside native code (a refused allocation in an
    // `rt_*` bridge, or an interpreter error a callback could not carry)
    // waits in its own slot; report it the way Tier 1 would.
    crate::env::gc_roots::check_memory_fault()?;
    if let Some(thrown) = pending_exception {
        return Err(crate::env::error::EvalError::Thrown(thrown));
    }
    Ok(result)
}
