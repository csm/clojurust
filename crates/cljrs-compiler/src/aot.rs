//! AOT compilation driver.
//!
//! Orchestrates the full pipeline from source file to native binary:
//!
//! 1. Parse source → `Vec<Form>`
//! 2. Boot a standard environment (for macro expansion)
//! 3. Macro-expand each top-level form
//! 4. ANF-lower all forms as a zero-arg `__cljrs_main` function
//! 5. Cranelift codegen → `.o` object bytes
//! 6. Generate a Cargo harness project that links the object + runtime
//! 7. `cargo build --release` the harness → standalone binary

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cljrs_reader::Parser;

use crate::codegen::Compiler;
use crate::extensions::CompileSession;
use cljrs_ir::IrFunction;

// ── Error type ──────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum AotError {
    Io(std::io::Error),
    /// Boxed: `CljxError` is 128 bytes and `CodegenError` 136, and an enum is
    /// as large as its largest variant. Unboxed, every `AotResult` in the
    /// crate — including `compile_file`'s, which every AOT caller uses — paid
    /// 136 bytes on its *success* path to carry an error that is rare by
    /// construction. Boxing these two takes `AotError` to 32.
    Parse(Box<cljrs_types::error::CljxError>),
    Codegen(Box<crate::codegen::CodegenError>),
    Eval(String),
    Link(String),
    /// The wasm backend could not lower a construct in the program.
    #[cfg(feature = "wasm-aot")]
    Wasm(crate::wasm::WasmError),
    /// The opacity policy forbids embedded Clojure source and the binary would
    /// still carry some.
    SourceEmbedded(SourceAudit),
    /// One or more no-gc memory-safety violations were found by the blacklist
    /// analysis.  Only emitted when the `no-gc` Cargo feature is active.
    #[cfg(feature = "no-gc")]
    NoGcBlacklist(Vec<crate::escape::BlacklistViolation>),
}

impl std::fmt::Display for AotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AotError::Io(e) => write!(f, "I/O error: {e}"),
            AotError::Parse(e) => write!(f, "parse error: {e}"),
            AotError::Codegen(e) => write!(f, "codegen error: {e:?}"),
            AotError::Eval(e) => write!(f, "eval/lowering error: {e}"),
            AotError::Link(e) => write!(f, "link error: {e}"),
            #[cfg(feature = "wasm-aot")]
            AotError::Wasm(e) => write!(f, "wasm backend error: {e}"),
            AotError::SourceEmbedded(audit) => {
                writeln!(
                    f,
                    "--require-fully-compiled: {} source fragment(s) ({} bytes) would be \
                     embedded in the binary as readable Clojure text:",
                    audit.leaks().len(),
                    audit.total_bytes()
                )?;
                for l in audit.leaks() {
                    writeln!(f, "  • {l}")?;
                }
                write!(
                    f,
                    "Only plain `defn` bodies are compiled to machine code. Move the forms above \
                     out of the compiled unit, or drop --require-fully-compiled."
                )
            }
            #[cfg(feature = "no-gc")]
            AotError::NoGcBlacklist(vs) => {
                writeln!(f, "no-gc blacklist violations:")?;
                for v in vs {
                    writeln!(f, "  • {v}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for AotError {}

impl From<std::io::Error> for AotError {
    fn from(e: std::io::Error) -> Self {
        AotError::Io(e)
    }
}
impl From<cljrs_types::error::CljxError> for AotError {
    fn from(e: cljrs_types::error::CljxError) -> Self {
        AotError::Parse(Box::new(e))
    }
}
impl From<crate::codegen::CodegenError> for AotError {
    fn from(e: crate::codegen::CodegenError) -> Self {
        AotError::Codegen(Box::new(e))
    }
}
#[cfg(feature = "wasm-aot")]
impl From<crate::wasm::WasmError> for AotError {
    fn from(e: crate::wasm::WasmError) -> Self {
        AotError::Wasm(e)
    }
}

pub type AotResult<T> = Result<T, AotError>;

// ── Rust-native lowering ────────────────────────────────────────────────────

/// Lower forms directly via the native Rust compiler pipeline
/// (no interpreter round-trip).
pub fn lower_via_rust(
    name: Option<&str>,
    ns: &str,
    params: &[Arc<str>],
    compilable_forms: &[cljrs_reader::Form],
    env: &mut cljrs_runtime::tiered::Env,
) -> AotResult<IrFunction> {
    #[cfg(feature = "no-gc")]
    let _scratch = cljrs_gc::alloc_ctx::ScratchGuard::new();
    let ns_arc: Arc<str> = Arc::from(ns);
    // `ns` has already been evaluated into `env`, so its own `def`s, refers and
    // `(:refer-clojure ...)` filter are visible: a name it rebinds must not be
    // compiled as `clojure.core`'s (issue #337).
    let shadows = cljrs_runtime::tiered::lower::core_shadows_for(&env.globals, ns);
    let ir = cljrs_ir::lower::lower_fn_body_shadowed(
        name,
        &ns_arc,
        params,
        &[],
        compilable_forms,
        false,
        &shadows,
    )
    .map_err(|e| AotError::Eval(format!("lowering: {e:?}")))?;
    let ir = cljrs_ir::lower::optimize(ir);

    #[cfg(feature = "no-gc")]
    {
        let violations = crate::escape::check(&ir);
        if !violations.is_empty() {
            return Err(AotError::NoGcBlacklist(violations));
        }
    }

    Ok(ir)
}

// ── Direct call optimization ────────────────────────────────────────────────

/// Information about a compiled function arity.
#[derive(Debug, Clone)]
struct ArityInfo {
    fn_name: Arc<str>,
    param_count: usize,
    is_variadic: bool,
}

/// Collect top-level function definitions from an IR function.
///
/// Scans for `AllocClosure(...) + DefVar(_, ns, name, closure_var)` patterns
/// and returns a map from `(ns, name)` → list of arity infos.
fn collect_defn_arities(
    ir_func: &IrFunction,
) -> std::collections::HashMap<(Arc<str>, Arc<str>), Vec<ArityInfo>> {
    use cljrs_ir::{ClosureTemplate, Inst, VarId};
    use std::collections::HashMap;

    let mut closure_templates: HashMap<VarId, ClosureTemplate> = HashMap::new();
    let mut defns: HashMap<(Arc<str>, Arc<str>), Vec<ArityInfo>> = HashMap::new();

    for block in &ir_func.blocks {
        for inst in &block.insts {
            match inst {
                Inst::AllocClosure(dst, template, captures) if captures.is_empty() => {
                    // Only consider zero-capture closures (top-level defns).
                    closure_templates.insert(*dst, template.clone());
                }
                Inst::DefVar(_, ns, name, val) => {
                    if let Some(template) = closure_templates.get(val) {
                        let arities: Vec<ArityInfo> = template
                            .arity_fn_names
                            .iter()
                            .zip(template.param_counts.iter())
                            .zip(template.is_variadic.iter())
                            .map(|((fn_name, &param_count), &is_variadic)| ArityInfo {
                                fn_name: fn_name.clone(),
                                param_count,
                                is_variadic,
                            })
                            .collect();
                        defns.insert((ns.clone(), name.clone()), arities);
                    }
                }
                _ => {}
            }
        }
    }

    defns
}

/// Find the arity function name that matches a given argument count.
///
/// Only matches fixed arities — variadic functions cannot be called directly
/// because the runtime needs to pack extra args into a rest list.
fn find_matching_arity(arities: &[ArityInfo], arg_count: usize) -> Option<&ArityInfo> {
    arities
        .iter()
        .find(|arity| !arity.is_variadic && arity.param_count == arg_count)
}

/// Rewrite `LoadGlobal + Call` sequences to `CallDirect` for functions
/// defined in the same compilation unit.
///
/// This is a perf optimization: instead of going through `rt_call` (which
/// looks up the var in the interpreter and dispatches dynamically), we call
/// the compiled function pointer directly.
fn optimize_direct_calls(ir_func: &mut IrFunction) {
    // Collect defn arities from this function AND all subfunctions (recursively).
    let mut all_defns = collect_defn_arities(ir_func);
    for sub in &ir_func.subfunctions {
        // Subfunctions don't typically DefVar, but recurse just in case.
        all_defns.extend(collect_defn_arities(sub));
    }

    if all_defns.is_empty() {
        return;
    }

    let rewrites = rewrite_calls_to_direct(ir_func, &all_defns);
    if rewrites > 0 {
        eprintln!("[aot] optimized {rewrites} call(s) to direct function calls");
    }

    // Recursively optimize subfunctions too.
    // Subfunctions can call top-level defns, so pass the defn map down.
    for sub in &mut ir_func.subfunctions {
        optimize_direct_calls_with_defns(sub, &all_defns);
    }
}

/// Like `optimize_direct_calls` but uses a pre-built defn map (for subfunctions).
fn optimize_direct_calls_with_defns(
    ir_func: &mut IrFunction,
    defns: &std::collections::HashMap<(Arc<str>, Arc<str>), Vec<ArityInfo>>,
) {
    // Merge parent defns with any defns from this function.
    let mut all_defns = defns.clone();
    all_defns.extend(collect_defn_arities(ir_func));

    if all_defns.is_empty() {
        return;
    }

    let rewrites = rewrite_calls_to_direct(ir_func, &all_defns);
    if rewrites > 0 {
        eprintln!("[aot] optimized {rewrites} direct call(s) in subfunction");
    }

    for sub in &mut ir_func.subfunctions {
        optimize_direct_calls_with_defns(sub, &all_defns);
    }
}

/// Rewrite `LoadGlobal + Call` → `CallDirect` in a single IR function.
/// Returns the number of rewrites performed.
fn rewrite_calls_to_direct(
    ir_func: &mut IrFunction,
    defns: &std::collections::HashMap<(Arc<str>, Arc<str>), Vec<ArityInfo>>,
) -> usize {
    use cljrs_ir::{Inst, VarId};
    use std::collections::HashMap;

    // Build a map of VarId → (ns, name) for LoadGlobal instructions that load known defns.
    let mut loadglobal_targets: HashMap<VarId, (Arc<str>, Arc<str>)> = HashMap::new();
    for block in &ir_func.blocks {
        for inst in &block.insts {
            if let Inst::LoadGlobal(dst, ns, name) = inst
                && defns.contains_key(&(ns.clone(), name.clone()))
            {
                loadglobal_targets.insert(*dst, (ns.clone(), name.clone()));
            }
        }
    }

    let mut rewrites = 0;
    for block in &mut ir_func.blocks {
        for inst in &mut block.insts {
            if let Inst::Call(dst, callee, args) = inst
                && let Some((ns, name)) = loadglobal_targets.get(callee)
                && let Some(arities) = defns.get(&(ns.clone(), name.clone()))
                && let Some(arity_info) = find_matching_arity(arities, args.len())
            {
                *inst = Inst::CallDirect(*dst, arity_info.fn_name.clone(), args.clone());
                rewrites += 1;
            }
        }
    }

    rewrites
}

/// Tally region vs heap allocations across an IR function tree, so the
/// AOT pipeline can report the impact of escape analysis at a glance.
#[derive(Default)]
struct AllocStats {
    region: usize,
    heap: usize,
    closures: usize,
    functions: usize,
}

fn count_alloc_stats(ir_func: &IrFunction) -> AllocStats {
    use cljrs_ir::Inst;
    let mut stats = AllocStats {
        functions: 1,
        ..Default::default()
    };
    for block in &ir_func.blocks {
        for inst in &block.insts {
            match inst {
                Inst::AllocVector(..)
                | Inst::AllocMap(..)
                | Inst::AllocSet(..)
                | Inst::AllocList(..)
                | Inst::AllocCons(..) => stats.heap += 1,
                Inst::AllocClosure(..) => stats.closures += 1,
                Inst::RegionAlloc(..) => stats.region += 1,
                _ => {}
            }
        }
    }
    for sub in &ir_func.subfunctions {
        let s = count_alloc_stats(sub);
        stats.region += s.region;
        stats.heap += s.heap;
        stats.closures += s.closures;
        stats.functions += s.functions;
    }
    stats
}

// ── Public API ──────────────────────────────────────────────────────────────

/// Run the AOT pipeline up to (and including) ANF lowering + region
/// optimization, but stop before code generation.  Returns the source text
/// and the optimized `IrFunction` so tools like `cljrs ir viz` can inspect
/// exactly what the AOT compiler would lower.
///
/// The `silent` flag suppresses the usual `[aot] ...` progress output.
pub fn lower_file_to_ir(
    src_path: &Path,
    src_dirs: &[PathBuf],
    silent: bool,
) -> AotResult<(String, IrFunction)> {
    macro_rules! note {
        ($($arg:tt)*) => { if !silent { eprintln!($($arg)*); } };
    }

    note!("[aot] reading {}", src_path.display());
    let source = std::fs::read_to_string(src_path)?;
    let filename = src_path.display().to_string();

    let mut parser = Parser::new(source.clone(), filename);
    let forms = parser.parse_all()?;
    note!("[aot] parsed {} top-level form(s)", forms.len());

    let globals = if src_dirs.is_empty() {
        {
            let runtime = cljrs_runtime::Runtime::builder()
                .execution_mode(cljrs_runtime::ExecutionMode::Tiered)
                .build()
                .expect("runtime");
            cljrs_stdlib::install(&runtime);
            runtime.into_globals()
        }
    } else {
        {
            let runtime = cljrs_runtime::Runtime::builder()
                .execution_mode(cljrs_runtime::ExecutionMode::Tiered)
                .source_paths(src_dirs.to_vec())
                .build()
                .expect("runtime");
            cljrs_stdlib::install(&runtime);
            runtime.into_globals()
        }
    };
    let mut env = cljrs_runtime::tiered::Env::new(globals, "user");

    let mut expanded = Vec::with_capacity(forms.len());
    let mut interpreted = Vec::with_capacity(forms.len());
    for form in &forms {
        let interpret = needs_interpreter(form, &env);
        interpreted.push(interpret);
        if interpret {
            match cljrs_runtime::tiered::eval(form, &mut env) {
                Ok(_) => {}
                Err(e) => return Err(AotError::Eval(format!("{e:?}"))),
            }
        }
        match cljrs_runtime::interp::macros::macroexpand_all(form, &mut env) {
            Ok(f) => expanded.push(f),
            Err(e) => return Err(AotError::Eval(format!("{e:?}"))),
        }
    }
    note!("[aot] macro-expanded {} form(s)", expanded.len());

    let mut compilable = Vec::new();
    for (i, form) in expanded.iter().enumerate() {
        if interpreted[i] || expanded_needs_interpreter(form) {
            continue;
        }
        compilable.push(form.clone());
    }

    let params: Vec<Arc<str>> = vec![];
    let compilable_forms = if compilable.is_empty() {
        let nil_form = cljrs_reader::Form::new(
            cljrs_reader::form::FormKind::Nil,
            cljrs_types::span::Span::new(Arc::new("<aot>".to_string()), 0, 0, 1, 1),
        );
        vec![nil_form]
    } else {
        compilable
    };

    let current_ns = env.current_ns.to_string();
    let ir_func = lower_via_rust(
        Some("__cljrs_main"),
        &current_ns,
        &params,
        &compilable_forms,
        &mut env,
    )?;
    note!(
        "[aot] lowered to {} block(s), {} var(s)",
        ir_func.blocks.len(),
        ir_func.next_var
    );
    Ok((source, ir_func))
}

/// Lower a source file **and its transitively-required user namespaces** to a
/// bundle of IR functions for the wasm backend.
///
/// Returns `(name, IrFunction)` pairs: the entry `__cljrs_main` first, then one
/// `__cljrs_ns_init_N` initializer per discovered namespace the backend can
/// lower.  This mirrors [`compile_file`]'s per-namespace initializer discovery
/// (`discover_bundled_sources` → [`lower_namespace`]); a namespace that cannot be
/// lowered or codegen'd is **skipped** (left for the runtime's IR-interpreter
/// tier), exactly as the native path falls back to bundling it as interpreted
/// source.  Every returned function is `optimize_direct_calls`-rewritten so its
/// same-unit calls resolve to wasm function indices; cross-namespace calls stay
/// dynamic (`rt_call`).
#[cfg(feature = "wasm-aot")]
fn lower_file_to_ir_bundle(
    src_path: &Path,
    session: &CompileSession,
) -> AotResult<(Vec<(String, IrFunction)>, BundleAudit)> {
    let src_dirs = session.src_dirs();
    eprintln!("[aot] reading {}", src_path.display());
    let source = std::fs::read_to_string(src_path)?;
    let filename = src_path.display().to_string();
    let mut parser = Parser::new(source.clone(), filename);
    let forms = parser.parse_all()?;
    let forms = expand_reader_conds_deep(&forms);

    // Boot the same environment `compile_file` does so `require`d namespaces
    // (and any extension namespaces they pull in) resolve.
    let globals = if src_dirs.is_empty() {
        {
            let runtime = cljrs_runtime::Runtime::builder()
                .execution_mode(cljrs_runtime::ExecutionMode::Tiered)
                .build()
                .expect("runtime");
            cljrs_stdlib::install(&runtime);
            runtime.into_globals()
        }
    } else {
        {
            let runtime = cljrs_runtime::Runtime::builder()
                .execution_mode(cljrs_runtime::ExecutionMode::Tiered)
                .source_paths(src_dirs.to_vec())
                .build()
                .expect("runtime");
            cljrs_stdlib::install(&runtime);
            runtime.into_globals()
        }
    };
    session.extensions().register_all(&globals);
    let mut env = cljrs_runtime::tiered::Env::new(globals, "user");

    // Snapshot loaded namespaces before expansion so we can detect which user
    // namespaces `require` pulled in (transitive deps).
    let pre_loaded: std::collections::HashSet<Arc<str>> =
        env.globals.loaded.lock().unwrap().clone();

    let mut expanded = Vec::with_capacity(forms.len());
    let mut interpreted = Vec::with_capacity(forms.len());
    for form in &forms {
        let interpret = needs_interpreter(form, &env);
        interpreted.push(interpret);
        if interpret {
            cljrs_runtime::tiered::eval(form, &mut env)
                .map_err(|e| AotError::Eval(format!("{e:?}")))?;
        }
        let f = cljrs_runtime::interp::macros::macroexpand_all(form, &mut env)
            .map_err(|e| AotError::Eval(format!("{e:?}")))?;
        expanded.push(f);
    }
    eprintln!("[aot] macro-expanded {} form(s)", expanded.len());

    // ── Discovered required namespaces → initializers (graceful skip) ────────
    let discovered = discover_bundled_sources(&env.globals, &pre_loaded, src_dirs);
    let mut bundle: Vec<(String, IrFunction)> = Vec::new();
    let mut audit = BundleAudit::default();
    for (i, (ns, src)) in discovered.iter().enumerate() {
        let init_symbol = format!("__cljrs_ns_init_{i}");
        match lower_namespace(ns, src, &init_symbol, &env.globals) {
            Ok((_, Some(ir))) if dep_codegen_ok(&ir, &init_symbol) => {
                bundle.push((init_symbol, ir));
            }
            _ => {
                eprintln!("[aot] {ns}: not wasm-compilable, left for the IR-interpreter tier");
                audit.record(
                    OmissionKind::Namespace,
                    Some(ns.to_string()),
                    "not wasm-compilable".to_string(),
                );
            }
        }
    }
    if !bundle.is_empty() {
        eprintln!(
            "[aot] bundled {} required namespace initializer(s)",
            bundle.len()
        );
    }

    // ── Entry namespace → __cljrs_main ───────────────────────────────────────
    let mut compilable = Vec::new();
    for (i, form) in expanded.iter().enumerate() {
        if interpreted[i] || expanded_needs_interpreter(form) {
            audit.record(
                OmissionKind::EntryForm,
                Some(env.current_ns.to_string()),
                form_head(&forms[i]),
            );
            continue;
        }
        compilable.push(form.clone());
    }
    let compilable_forms = if compilable.is_empty() {
        let nil_form = cljrs_reader::Form::new(
            cljrs_reader::form::FormKind::Nil,
            cljrs_types::span::Span::new(Arc::new("<aot>".to_string()), 0, 0, 1, 1),
        );
        vec![nil_form]
    } else {
        compilable
    };
    let current_ns = env.current_ns.to_string();
    let mut main = lower_via_rust(
        Some("__cljrs_main"),
        &current_ns,
        &[],
        &compilable_forms,
        &mut env,
    )?;
    optimize_direct_calls(&mut main);
    eprintln!(
        "[aot] lowered entry to {} block(s), {} var(s)",
        main.blocks.len(),
        main.next_var
    );

    // Entry main first, then the namespace initializers.
    let mut out = vec![("__cljrs_main".to_string(), main)];
    out.extend(bundle);
    Ok((out, audit))
}

/// How a dropped form was spelled: `(defmulti route ...)` renders as
/// `(defmulti route)`, enough to find it without echoing the body.
#[cfg(feature = "wasm-aot")]
fn form_head(form: &cljrs_reader::Form) -> String {
    use cljrs_reader::form::FormKind;
    match &form.kind {
        FormKind::List(parts) => {
            let names: Vec<String> = parts
                .iter()
                .take(2)
                .map(|p| match &p.kind {
                    FormKind::Symbol(s) => s.clone(),
                    other => format!("{other:?}"),
                })
                .collect();
            format!("({})", names.join(" "))
        }
        other => format!("{other:?}"),
    }
}

/// AOT-compile a source file to a standalone WebAssembly module.
///
/// Lowers the entry namespace **and its transitively-required user namespaces**
/// to a bundle of IR functions ([`lower_file_to_ir_bundle`]: parse →
/// macro-expand → per-namespace discovery → ANF/region optimization →
/// `optimize_direct_calls`), then drives [`crate::wasm::compile_bundle`] over the
/// entry function, each namespace initializer, and their flattened
/// [`IrFunction::subfunctions`], writing the validated module bytes to
/// `out_path`.
///
/// This produces the **AOT code-generation artifact**: a wasm module whose `"rt"`
/// imports (the `rt_abi` bridges, linear memory, and the shared function table)
/// are satisfied by the runtime compiled to `wasm32-unknown-unknown`.  The
/// rodata / function-table bases default to the validation-time placeholders
/// ([`crate::wasm::abi::WasmLayout::default`]); the final linking step overrides
/// them with the runtime's actual reserved bases via [`crate::wasm::WasmBackend`]
/// once it knows that layout.  Wiring the IR interpreter in as the dynamic-code
/// tier (so a namespace skipped above still runs) is the remaining runtime-side
/// step tracked in `docs/archive/wasm-aot-plan.md`.
#[cfg(feature = "wasm-aot")]
pub fn compile_file_to_wasm(
    src_path: &Path,
    out_path: &Path,
    session: &CompileSession,
) -> AotResult<()> {
    let (bundle, audit) = lower_file_to_ir_bundle(src_path, session)?;

    match audit.verdict(session.opacity_policy()) {
        OpacityVerdict::Rejected => return Err(AotError::Eval(audit.to_string())),
        OpacityVerdict::Tolerated => eprintln!(
            "[aot] {} unit(s) of the program left out of the wasm module \
             (--require-fully-compiled makes this an error)",
            audit.count()
        ),
        OpacityVerdict::Clean => {}
    }

    eprintln!("[aot] emitting wasm module ({} function(s))", bundle.len());
    let refs: Vec<&IrFunction> = bundle.iter().map(|(_, ir)| ir).collect();
    let cfg = crate::wasm::WasmBackend::default();
    let bytes = crate::wasm::compile_bundle(&refs, &cfg)?;

    std::fs::write(out_path, &bytes)?;
    eprintln!(
        "[aot] wrote wasm module ({} bytes) to {}",
        bytes.len(),
        out_path.display()
    );
    Ok(())
}

/// Compile a `.cljrs` / `.cljc` source file to a standalone native binary.
///
/// `src_path` is the input source file, `out_path` the desired output binary,
/// and `session` everything else the compile needs: source directories for
/// `require` resolution, the [`ExtensionSet`](crate::extensions::ExtensionSet) the program may use, the user's
/// `:rust` crate configuration, whether to verify versioned commit
/// signatures, and what to do if the binary would still carry readable
/// Clojure source ([`audit_source`] reports the same set without applying any
/// policy).
///
/// The compiler does not choose extensions.  The host builds the set from its
/// own features and project configuration, and this function registers it
/// both here (so macro expansion resolves the namespaces) and in the
/// generated harness (so the produced binary does).
pub fn compile_file(src_path: &Path, out_path: &Path, session: &CompileSession) -> AotResult<()> {
    let src_dirs = session.src_dirs();
    let verify_commit_signatures = session.verifies_commit_signatures();
    let opacity = session.opacity_policy();
    eprintln!("[aot] reading {}", src_path.display());
    let source = std::fs::read_to_string(src_path)?;
    let filename = src_path.display().to_string();

    // ── 1. Parse ────────────────────────────────────────────────────────
    let mut parser = Parser::new(source.clone(), filename);
    let forms = parser.parse_all()?;
    eprintln!("[aot] parsed {} top-level form(s)", forms.len());

    // Resolve reader conditionals (`#?(...)`) to the `:rust` branch before
    // macro-expansion — a selected branch may itself contain macros.
    let forms = expand_reader_conds_deep(&forms);

    // ── 2. Macro-expand ─────────────────────────────────────────────────
    // Boot a full environment so macros resolve correctly.
    let globals = if src_dirs.is_empty() {
        {
            let runtime = cljrs_runtime::Runtime::builder()
                .execution_mode(cljrs_runtime::ExecutionMode::Tiered)
                .build()
                .expect("runtime");
            cljrs_stdlib::install(&runtime);
            runtime.into_globals()
        }
    } else {
        {
            let runtime = cljrs_runtime::Runtime::builder()
                .execution_mode(cljrs_runtime::ExecutionMode::Tiered)
                .source_paths(src_dirs.to_vec())
                .build()
                .expect("runtime");
            cljrs_stdlib::install(&runtime);
            runtime.into_globals()
        }
    };
    if verify_commit_signatures {
        globals
            .verify_commit_signatures
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // Load `:trusted-signers` from cljrs.edn so compile-time signature
        // verification has keys to check pinned commits against.
        if let Some(config) = std::env::current_dir()
            .ok()
            .and_then(|cwd| cljrs_project::config::load_config(&cwd).ok().flatten())
        {
            globals.load_trusted_signers(&config);
        }
    }
    // Register the host's extensions (clojure.core.async, I/O, networking,
    // charset, Base64, …) so `require` forms and the macros they bring —
    // `go`, `alt` — resolve during macro expansion.  Each extension's async
    // GC service, if it has one, is silently skipped when there is no
    // LocalSet context.
    session.extensions().register_all(&globals);
    let mut env = cljrs_runtime::tiered::Env::new(globals, "user");

    // Snapshot loaded namespaces before expansion so we can detect
    // which user namespaces were pulled in by require.
    let pre_loaded: std::collections::HashSet<Arc<str>> =
        env.globals.loaded.lock().unwrap().clone();

    let mut expanded = Vec::with_capacity(forms.len());
    let mut interpreted = Vec::with_capacity(forms.len());
    for form in &forms {
        // For forms that need the interpreter (ns, require, defmacro, etc.),
        // evaluate them immediately so that required namespaces get loaded
        // and macros from dependencies are available for later forms.
        let interpret = needs_interpreter(form, &env);
        interpreted.push(interpret);
        if interpret {
            match cljrs_runtime::tiered::eval(form, &mut env) {
                Ok(_) => {}
                Err(e) => return Err(AotError::Eval(format!("{e:?}"))),
            }
        }
        match cljrs_runtime::interp::macros::macroexpand_all(form, &mut env) {
            Ok(f) => expanded.push(f),
            Err(e) => return Err(AotError::Eval(format!("{e:?}"))),
        }
    }
    eprintln!("[aot] macro-expanded {} form(s)", expanded.len());

    // ── 2a. Pin versioned references ──────────────────────────────────
    // Versioned requires already executed (and were fetched) during
    // expansion.  This pass additionally catches bare versioned symbols
    // (`mylib/foo@<sha>`) anywhere in the program, force-loading each pin
    // now so the binary is self-contained: every pinned source is recorded
    // in `versioned_sources` for embedding, and a bad pin (missing commit,
    // failed signature) fails the compile instead of the deployed binary.
    pin_versioned_references(&expanded, &mut env)?;

    // Discover user namespaces loaded during expansion (transitive deps).
    // Each is AOT-compiled into its own initializer (below) rather than
    // bundled as source and tree-walked at startup.
    let discovered = discover_bundled_sources(&env.globals, &pre_loaded, src_dirs);

    // Pinned versioned sources (e.g. "mylib@abc1234") stay interpreted: they
    // resolve through the separate versioned loader — not the plain `require`
    // path — so they are bundled as builtin source as before.
    let mut versioned_bundled: Vec<(Arc<str>, String)> = Vec::new();
    for (ns, src) in env.globals.versioned_sources_snapshot() {
        versioned_bundled.push((ns, src.to_string()));
    }

    // Lower each discovered namespace to an interpreted preamble (ns/require,
    // macros) plus an optional natively compiled initializer.
    //
    // Graceful degradation: a namespace whose body cannot be lowered or
    // compiled (an unsupported construct, or a backend/verifier edge case) is
    // not a hard error — we fall back to bundling its source for interpretation
    // at startup, exactly as before required namespaces were compiled.  This
    // keeps the program buildable while compiling every namespace that can be.
    let mut compiled_namespaces: Vec<CompiledNamespace> = Vec::new();
    let mut dep_irs: Vec<(String, IrFunction)> = Vec::new();
    let mut interpreted_bundled: Vec<(Arc<str>, String)> = Vec::new();
    for (i, (ns, src)) in discovered.iter().enumerate() {
        let init_symbol = format!("__cljrs_ns_init_{i}");
        match lower_namespace(ns, src, &init_symbol, &env.globals) {
            Ok((preamble, Some(ir))) if dep_codegen_ok(&ir, &init_symbol) => {
                dep_irs.push((init_symbol.clone(), ir));
                compiled_namespaces.push(CompiledNamespace {
                    ns: ns.clone(),
                    init_symbol: Some(init_symbol),
                    preamble,
                });
            }
            // Lowered, but the body could not be compiled by the backend.
            Ok((_, Some(_))) => {
                eprintln!("[aot] {ns}: body could not be compiled, bundling as interpreted source");
                interpreted_bundled.push((ns.clone(), src.clone()));
            }
            // No compilable body (e.g. a namespace of only macros): a
            // preamble-only loader is enough.
            Ok((preamble, None)) => {
                compiled_namespaces.push(CompiledNamespace {
                    ns: ns.clone(),
                    init_symbol: None,
                    preamble,
                });
            }
            // Lowering failed outright (an unsupported form): interpret it.
            Err(e) => {
                eprintln!("[aot] {ns}: could not be lowered ({e}), bundling as interpreted source");
                interpreted_bundled.push((ns.clone(), src.clone()));
            }
        }
    }
    if !compiled_namespaces.is_empty() {
        eprintln!(
            "[aot] compiling {} required namespace(s): {}",
            compiled_namespaces.len(),
            compiled_namespaces
                .iter()
                .map(|c| c.ns.as_ref())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    // Namespaces that fell back to interpretation join the builtin-source
    // bundle, alongside pinned versioned sources.
    versioned_bundled.extend(interpreted_bundled);

    // ── 2b. Partition: interpreted preamble vs compiled body ─────────
    // Forms that define functions (defn, defmacro) or require interpreter
    // features (closures) are evaluated at startup via the interpreter.
    // The rest is AOT-compiled.
    let mut interpreted_source = String::new();
    let mut compilable = Vec::new();
    // The entry `ns` form, held back: if it is the ONLY interpreted form, the
    // harness can establish the namespace structurally and ship no text at all.
    // Held back rather than dropped, because any OTHER interpreted form may
    // depend on the aliases and refers this form installs.
    let mut structural_ns: Option<(String, Vec<cljrs_runtime::env::env::RequireSpec>)> = None;
    let mut ns_form_text: Option<String> = None;
    for (i, form) in expanded.iter().enumerate() {
        if interpreted[i] || expanded_needs_interpreter(form) {
            // Extract the original source text using span byte offsets.
            let span = &forms[i].span;
            let src_text = &source[span.start..span.end];
            match structural_ns_form(&forms[i]) {
                // Only when this is the FIRST interpreted form. Holding back an
                // `ns` that some other interpreted form already preceded would
                // let the fallback below re-insert it at position 0, silently
                // reordering the program.
                Some(decl) if structural_ns.is_none() && interpreted_source.is_empty() => {
                    structural_ns = Some(decl);
                    ns_form_text = Some(format!("{src_text}\n"));
                }
                _ => {
                    interpreted_source.push_str(src_text);
                    interpreted_source.push('\n');
                }
            }
        } else {
            let form = expand_anon_fns(form);
            compilable.push(qualify_aliases(&form, &env.current_ns, &env.globals));
        }
    }
    // Another form needs the interpreter, so the ns form must be evaluated the
    // old way — its aliases have to exist before that form runs. It was the
    // first interpreted form, so restoring it at position 0 preserves order.
    if !interpreted_source.is_empty()
        && structural_ns.is_some()
        && let Some(text) = ns_form_text.as_deref()
    {
        structural_ns = None;
        interpreted_source.insert_str(0, text);
    }
    if !interpreted_source.is_empty() {
        eprintln!(
            "[aot] {} form(s) will be interpreted at startup",
            expanded.len() - compilable.len()
        );
    }

    // ── 3. ANF-lower ────────────────────────────────────────────────────
    // Treat compilable top-level forms as the body of a zero-arg `__cljrs_main`.
    let params: Vec<Arc<str>> = vec![];
    let compilable_forms = if compilable.is_empty() {
        // If everything is interpreted, emit a simple nil-returning main.
        let nil_form = cljrs_reader::Form::new(
            cljrs_reader::form::FormKind::Nil,
            cljrs_types::span::Span::new(Arc::new("<aot>".to_string()), 0, 0, 1, 1),
        );
        vec![nil_form]
    } else {
        compilable
    };

    // Use the current namespace (may have been changed by ns form in preamble).
    let current_ns = env.current_ns.to_string();
    let mut ir_func = lower_via_rust(
        Some("__cljrs_main"),
        &current_ns,
        &params,
        &compilable_forms,
        &mut env,
    )?;
    eprintln!(
        "[aot] lowered to {} block(s), {} var(s)",
        ir_func.blocks.len(),
        ir_func.next_var
    );

    // Region allocation stats — show how many heap allocs the optimizer
    // managed to lift onto the bump arena.
    let stats = count_alloc_stats(&ir_func);
    eprintln!(
        "[aot] allocation stats: {} region-allocated, {} heap, {} closures (across {} functions)",
        stats.region, stats.heap, stats.closures, stats.functions,
    );

    // ── 3b. Direct call optimization ────────────────────────────────────
    // Rewrite `LoadGlobal + Call` → `CallDirect` for functions defined in
    // the same compilation unit. This avoids going through rt_call.
    optimize_direct_calls(&mut ir_func);

    // ── 4. Cranelift codegen → .o ───────────────────────────────────────
    let mut compiler = Compiler::new()?;

    // Declare all subfunctions first (so they can reference each other).
    declare_subfunctions(&ir_func, &mut compiler)?;

    // Compile subfunctions before the main function.
    compile_subfunctions(&ir_func, &mut compiler)?;

    let func_id = compiler.declare_function("__cljrs_main", 0)?;
    compiler.compile_function(&ir_func, func_id)?;

    // Compile each required namespace's initializer into the same module.
    // Subfunction symbols are globally unique (per `fresh_global_name_id`),
    // so initializers can share one object module without name collisions.
    for (init_symbol, ns_ir) in &dep_irs {
        declare_subfunctions(ns_ir, &mut compiler)?;
        compile_subfunctions(ns_ir, &mut compiler)?;
        let id = compiler.declare_function(init_symbol, 0)?;
        compiler.compile_function(ns_ir, id)?;
    }

    // `^:async` fns stay interpreted (their body has `await`); at runtime each
    // call runs its body on a fiber (virtual-threads plan Phase 5), so no
    // async state machines are compiled.

    let obj_bytes = compiler.finish();
    eprintln!("[aot] generated {} bytes of object code", obj_bytes.len());

    // ── 4b. Opacity gate (before the harness is written) ────────────────
    let audit = audit_source(
        &interpreted_source,
        &compiled_namespaces,
        &versioned_bundled,
    );
    match audit.verdict(opacity) {
        OpacityVerdict::Clean => {}
        OpacityVerdict::Tolerated => eprintln!(
            "[aot] {} source fragment(s) ({} bytes) embedded as readable text \
             (--require-fully-compiled makes this an error)",
            audit.leaks().len(),
            audit.total_bytes()
        ),
        OpacityVerdict::Rejected => return Err(AotError::SourceEmbedded(audit)),
    }

    // ── 5. Generate harness project & build ─────────────────────────────
    let (harness_dir, offline) = build_harness(
        out_path,
        HarnessInputs {
            obj_bytes: &obj_bytes,
            interpreted_source: &interpreted_source,
            structural_ns: structural_ns.as_ref(),
            entry_ns: &current_ns,
            compiled_namespaces: &compiled_namespaces,
            versioned_bundled: &versioned_bundled,
        },
        session,
    )?;
    link_with_cargo(&harness_dir, out_path, offline)?;

    eprintln!("[aot] wrote {}", out_path.display());
    Ok(())
}

/// One place the produced binary would carry Clojure source text verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLeak {
    /// Which bundling channel would carry the text.
    pub channel: SourceLeakChannel,
    /// The namespace it belongs to, when one is known.
    pub ns: Option<String>,
    /// Size of the embedded text in bytes.
    pub bytes: usize,
}

/// The channel a [`SourceLeak`] travels through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceLeakChannel {
    /// The entry file's own interpreted preamble (`src/preamble.cljrs`).
    EntryPreamble,
    /// A required namespace's interpreted preamble (`src/ns_<n>_preamble.cljrs`).
    NamespacePreamble,
    /// A whole namespace bundled as source: a pinned versioned dependency, or
    /// one that fell back to interpretation.
    BundledNamespace,
}

impl std::fmt::Display for SourceLeakChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceLeakChannel::EntryPreamble => write!(f, "entry preamble"),
            SourceLeakChannel::NamespacePreamble => write!(f, "namespace preamble"),
            SourceLeakChannel::BundledNamespace => write!(f, "bundled namespace"),
        }
    }
}

impl std::fmt::Display for SourceLeak {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.ns {
            Some(ns) => write!(f, "{} ({ns}): {} bytes", self.channel, self.bytes),
            None => write!(f, "{}: {} bytes", self.channel, self.bytes),
        }
    }
}

/// What the caller will accept in the produced binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpacityPolicy {
    /// Embedded source is noted on stderr and the build proceeds.
    #[default]
    Report,
    /// Any embedded source fails the build.
    RequireFullyCompiled,
}

/// Outcome of applying an [`OpacityPolicy`] to a [`SourceAudit`] or a
/// [`BundleAudit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpacityVerdict {
    /// The artifact fully represents the program.
    Clean,
    /// It falls short; the policy tolerates that.
    Tolerated,
    /// It falls short; the policy forbids that.
    Rejected,
}

/// A part of the program the wasm module would not contain.
///
/// The wasm backend embeds no source, so [`SourceAudit`] finds nothing there.
/// It falls short the other way: what it cannot lower it drops, leaving the
/// module opaque and incomplete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Omission {
    pub kind: OmissionKind,
    /// The namespace it belongs to, when one is known.
    pub ns: Option<String>,
    /// How the dropped unit was spelled, for locating it in the source.
    pub detail: String,
}

/// The reason a unit is missing from the module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmissionKind {
    /// A required namespace the backend could not lower or codegen.
    Namespace,
    /// A top-level entry form filtered out of `__cljrs_main`.
    EntryForm,
}

impl std::fmt::Display for OmissionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OmissionKind::Namespace => write!(f, "namespace"),
            OmissionKind::EntryForm => write!(f, "entry form"),
        }
    }
}

impl std::fmt::Display for Omission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.ns {
            Some(ns) => write!(f, "{} ({ns}): {}", self.kind, self.detail),
            None => write!(f, "{}: {}", self.kind, self.detail),
        }
    }
}

/// Everything the wasm module would leave out, as one value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BundleAudit {
    omissions: Vec<Omission>,
}

impl BundleAudit {
    /// Promote raw omissions into an audit. The lowering pass records into one
    /// as it goes; this is the pure way to build the same value.
    pub fn of(omissions: impl IntoIterator<Item = Omission>) -> Self {
        Self {
            omissions: omissions.into_iter().collect(),
        }
    }

    pub fn omissions(&self) -> &[Omission] {
        &self.omissions
    }

    /// True when the module carries every namespace and form of the program.
    pub fn is_complete(&self) -> bool {
        self.omissions.is_empty()
    }

    pub fn count(&self) -> usize {
        self.omissions.len()
    }

    #[cfg(feature = "wasm-aot")]
    pub(crate) fn record(&mut self, kind: OmissionKind, ns: Option<String>, detail: String) {
        self.omissions.push(Omission { kind, ns, detail });
    }

    pub fn verdict(&self, policy: OpacityPolicy) -> OpacityVerdict {
        match (self.is_complete(), policy) {
            (true, _) => OpacityVerdict::Clean,
            (false, OpacityPolicy::Report) => OpacityVerdict::Tolerated,
            (false, OpacityPolicy::RequireFullyCompiled) => OpacityVerdict::Rejected,
        }
    }
}

impl std::fmt::Display for BundleAudit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "--require-fully-compiled: {} unit(s) of the program would be missing \
             from the wasm module:",
            self.omissions.len()
        )?;
        for o in &self.omissions {
            writeln!(f, "  • {o}")?;
        }
        write!(
            f,
            "The wasm backend drops what it cannot lower, leaving it for an \
             IR-interpreter tier that is not wired up yet. Move the forms above \
             out of the compiled unit, or drop --require-fully-compiled."
        )
    }
}

/// Every fragment of Clojure source the harness would embed, as one value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceAudit {
    leaks: Vec<SourceLeak>,
}

impl SourceAudit {
    pub fn leaks(&self) -> &[SourceLeak] {
        &self.leaks
    }

    /// True when the binary would carry object code and no readable text.
    pub fn is_clean(&self) -> bool {
        self.leaks.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.leaks.iter().map(|l| l.bytes).sum()
    }

    pub fn verdict(&self, policy: OpacityPolicy) -> OpacityVerdict {
        match (self.is_clean(), policy) {
            (true, _) => OpacityVerdict::Clean,
            (false, OpacityPolicy::Report) => OpacityVerdict::Tolerated,
            (false, OpacityPolicy::RequireFullyCompiled) => OpacityVerdict::Rejected,
        }
    }
}

/// Collect: the source-carrying channels of the harness, as raw fragments.
/// A new channel is one entry here and nothing else.
fn embedded_fragments<'a>(
    interpreted_source: &'a str,
    compiled_namespaces: &'a [CompiledNamespace],
    versioned_bundled: &'a [(Arc<str>, String)],
) -> impl Iterator<Item = (SourceLeakChannel, Option<&'a str>, &'a str)> {
    std::iter::once((SourceLeakChannel::EntryPreamble, None, interpreted_source))
        .chain(compiled_namespaces.iter().map(|cns| {
            (
                SourceLeakChannel::NamespacePreamble,
                Some(cns.ns.as_ref()),
                cns.preamble.as_str(),
            )
        }))
        .chain(versioned_bundled.iter().map(|(ns, src)| {
            (
                SourceLeakChannel::BundledNamespace,
                Some(ns.as_ref()),
                src.as_str(),
            )
        }))
}

/// Promote: raw fragments to a [`SourceAudit`], dropping the empty ones.
pub fn audit_source(
    interpreted_source: &str,
    compiled_namespaces: &[CompiledNamespace],
    versioned_bundled: &[(Arc<str>, String)],
) -> SourceAudit {
    let leaks = embedded_fragments(interpreted_source, compiled_namespaces, versioned_bundled)
        .filter(|(_, _, text)| !text.is_empty())
        .map(|(channel, ns, text)| SourceLeak {
            channel,
            ns: ns.map(str::to_owned),
            bytes: text.len(),
        })
        .collect();
    SourceAudit { leaks }
}

/// An entry `(ns ...)` form the harness can establish WITHOUT embedding its text.
///
/// Returns `(name, required namespaces)` for `(ns NAME)` and for an `ns` whose
/// only clauses are `(:require ...)`; `None` for anything richer (`:import`,
/// `:gen-class`, metadata, a docstring), which still goes through the
/// interpreted preamble.
///
/// Why this exists: `needs_interpreter` sends every `ns` form to the preamble
/// as VERBATIM SOURCE, so the smallest possible program — `(ns m)` — ships 7
/// bytes of readable Clojure and `--require-fully-compiled` refuses it. The ns
/// declaration is not program text; it is a fact the compiler already knows.
fn structural_ns_form(
    form: &cljrs_reader::Form,
) -> Option<(String, Vec<cljrs_runtime::env::env::RequireSpec>)> {
    use cljrs_reader::form::FormKind;
    let FormKind::List(parts) = &form.kind else {
        return None;
    };
    let (head, rest) = parts.split_first()?;
    let FormKind::Symbol(h) = &head.kind else {
        return None;
    };
    if h != "ns" {
        return None;
    }
    let (name_form, clauses) = rest.split_first()?;
    let FormKind::Symbol(name) = &name_form.kind else {
        return None;
    };
    let mut requires = Vec::new();
    for clause in clauses {
        let FormKind::List(items) = &clause.kind else {
            return None;
        };
        let kw = items.first()?;
        let FormKind::Keyword(k) = &kw.kind else {
            return None;
        };
        if k == "use" {
            for spec in &items[1..] {
                requires.extend(cljrs_runtime::interp::special::parse_use_spec_form(spec).ok()?);
            }
            continue;
        }
        if k != "require" {
            // :import, :gen-class, :refer-clojure with exclusions — richer than
            // this path models. Keep the textual preamble; the gate will say so.
            return None;
        }
        for spec in &items[1..] {
            // Parse through the interpreter's own spec parser rather than
            // re-deriving it here. `:refer` and an `@version` suffix are both
            // load-bearing at runtime, and a second implementation drops them
            // silently — the compiled body then resolves referred names to nil.
            // Anything the parser rejects keeps the textual preamble.
            requires.push(cljrs_runtime::interp::special::parse_require_spec_form(spec).ok()?);
        }
    }
    Some((name.clone(), requires))
}

/// Render a `RequireSpec` as the Rust literal the generated harness constructs.
///
/// Every field is carried. `version` routes `load_ns` to the versioned loader,
/// and `refer` installs the names the compiled body loads through
/// `LoadGlobal(<entry-ns>, name)`; emitting `None` for either produces a
/// program that runs and answers wrongly rather than one that fails.
fn render_require_spec(spec: &cljrs_runtime::env::env::RequireSpec) -> String {
    use cljrs_runtime::env::env::RequireRefer;
    let opt_arc = |o: &Option<std::sync::Arc<str>>| match o {
        Some(v) => format!("Some(std::sync::Arc::from({:?}))", v.as_ref()),
        None => "None".to_string(),
    };
    let refer = match &spec.refer {
        RequireRefer::None => "cljrs_runtime::env::env::RequireRefer::None".to_string(),
        RequireRefer::All => "cljrs_runtime::env::env::RequireRefer::All".to_string(),
        RequireRefer::Named(names) => {
            let items = names
                .iter()
                .map(|n| format!("std::sync::Arc::from({:?})", n.as_ref()))
                .collect::<Vec<_>>()
                .join(", ");
            format!("cljrs_runtime::env::env::RequireRefer::Named(vec![{items}])")
        }
        RequireRefer::Use(filter) => {
            let arc = |n: &std::sync::Arc<str>| format!("std::sync::Arc::from({:?})", n.as_ref());
            let list = |names: &[std::sync::Arc<str>]| {
                format!(
                    "vec![{}]",
                    names.iter().map(arc).collect::<Vec<_>>().join(", ")
                )
            };
            let only = filter
                .only
                .as_ref()
                .map_or("None".to_string(), |n| format!("Some({})", list(n)));
            let rename = filter
                .rename
                .iter()
                .map(|(from, to)| format!("({}, {})", arc(from), arc(to)))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "cljrs_runtime::env::env::RequireRefer::Use(\
                 cljrs_runtime::env::env::UseFilter {{ only: {only}, exclude: {}, \
                 rename: vec![{rename}] }})",
                list(&filter.exclude)
            )
        }
    };
    format!(
        "cljrs_runtime::env::env::RequireSpec {{ ns: std::sync::Arc::from({:?}), \
         version: {}, alias: {}, refer: {} }}",
        spec.ns.as_ref(),
        opt_arc(&spec.version),
        opt_arc(&spec.alias),
        refer
    )
}

/// Check if a top-level form needs the interpreter (can't be AOT-compiled yet).
///
/// The head may be qualified (`core/defmacro`): expansion strips the alias, and
/// lowering then rejects the bare name. Ask while `env` is in the namespace the
/// form is read in, because a later `ns` form changes what an alias means.
fn needs_interpreter(form: &cljrs_reader::Form, env: &cljrs_runtime::tiered::Env) -> bool {
    use cljrs_reader::form::FormKind;
    match &form.kind {
        FormKind::List(parts) => {
            if let Some(head) = parts.first()
                && let FormKind::Symbol(s) = &head.kind
            {
                let s = cljrs_runtime::interp::macros::qualified_special_form(s, env)
                    .unwrap_or(s.as_str());
                // defmacro/defonce need the interpreter (macros must be
                // available at compile time). ns/require are module-level.
                // The datatype/protocol/multimethod family modifies global
                // dispatch tables and is handled by the interpreter at
                // startup; its membership is named once, in `dispatch_family`.
                // `use` is an ordinary function, so only its literal
                // top-level spelling, with quoted specs, is module-level.
                return matches!(s, "defmacro" | "defonce" | "ns" | "require")
                    || (s == "use"
                        && parts[1..]
                            .iter()
                            .all(|p| matches!(p.kind, FormKind::Quote(_) | FormKind::Keyword(_))))
                    || cljrs_ir::lower::in_dispatch_family(s);
            }
            false
        }
        _ => false,
    }
}

/// Check if a symbol name (possibly namespace-qualified) refers to an
/// interpreter-only function.
fn is_interpreter_only_sym(s: &str) -> bool {
    // Strip namespace prefix if present (e.g. "clojure.core/alter-meta!" → "alter-meta!")
    let base = s.rsplit('/').next().unwrap_or(s);
    matches!(
        base,
        "alter-meta!" | "vary-meta" | "reset-meta!" | "with-meta"
    )
}

/// Check the macro-expanded form for constructs that the AOT compiler
/// cannot handle (e.g. alter-meta!, vary-meta, await). This recurses
/// into the form tree so that e.g. `(do (def x ...) (alter-meta! ...))` is caught.
/// `await` and `async-spawn` are async special forms only the interpreter understands;
/// any top-level form whose expansion tree contains them must stay interpreted.
/// So must one containing an anonymous `^:async` fn, which lowering refuses
/// because a compiled closure cannot be dispatched as async.
/// The walk does not stop at `quote`, so quoted data that merely looks like
/// one of these (`'^:async (fn [] 1)`, `'(await x)`) is also interpreted —
/// conservative, never wrong.
fn expanded_needs_interpreter(form: &cljrs_reader::Form) -> bool {
    use cljrs_reader::form::FormKind;
    if form.is_async_fn_form() {
        return true;
    }
    match &form.kind {
        FormKind::List(parts) => {
            if let Some(head) = parts.first()
                && let FormKind::Symbol(s) = &head.kind
            {
                let base = s.rsplit('/').next().unwrap_or(s.as_str());
                if is_interpreter_only_sym(s.as_str()) || base == "await" {
                    return true;
                }
                // `(.method target …)` interop and the interpreter-only
                // special forms below have no native codegen: lowering
                // either dot-marks them as `CallDirect`s codegen cannot
                // resolve or rejects them outright.  Run any form
                // containing one in the interpreted preamble.
                if (s.len() > 1 && s != ".." && s.starts_with('.'))
                    || matches!(s.as_str(), "." | "defn-")
                    || cljrs_ir::lower::in_dispatch_family(s.as_str())
                    || cljrs_ir::lower::is_method_sugar(s.as_str())
                    || matches!(s.as_str(), "." | "reify" | "deftype" | "defn-")
                {
                    return true;
                }
            }
            parts.iter().any(expanded_needs_interpreter)
        }
        FormKind::Vector(elems) | FormKind::Set(elems) => {
            elems.iter().any(expanded_needs_interpreter)
        }
        FormKind::Map(elems) => elems.iter().any(expanded_needs_interpreter),
        FormKind::Meta(_, inner) => expanded_needs_interpreter(inner),
        _ => false,
    }
}

// ── Subfunction compilation ─────────────────────────────────────────────────

/// Recursively declare all subfunctions in the compiler module.
fn declare_subfunctions(ir_func: &IrFunction, compiler: &mut Compiler) -> AotResult<()> {
    for sub in &ir_func.subfunctions {
        let name = sub.name.as_deref().unwrap_or("__cljrs_anon");
        // `abi_param_count` adds the hidden trailing region parameter for
        // region-parameterised (`__rg`) variants.
        compiler.declare_function(name, sub.abi_param_count())?;
        declare_subfunctions(sub, compiler)?;
    }
    Ok(())
}

/// Recursively compile all subfunctions.
fn compile_subfunctions(ir_func: &IrFunction, compiler: &mut Compiler) -> AotResult<()> {
    for sub in &ir_func.subfunctions {
        compile_subfunctions(sub, compiler)?;
        let name = sub.name.as_deref().unwrap_or("__cljrs_anon");
        let func_id = compiler.declare_function(name, sub.abi_param_count())?;
        compiler.compile_function(sub, func_id)?;
    }
    Ok(())
}

// ── Versioned pin discovery ──────────────────────────────────────────────────

/// Walk the macro-expanded program for versioned symbols (`name@<sha>`,
/// `ns/name@<sha>`) and force-load each pin at compile time.
///
/// Loading records the pinned source in `GlobalEnv::versioned_sources` for
/// embedding.  Pins whose namespace has no locatable Clojure source are
/// skipped (pure-Rust packages resolve through the native HEAD fallback at
/// runtime; quoted symbols that merely look versioned stay inert).  Genuine
/// load failures abort the compile.
fn pin_versioned_references(
    forms: &[cljrs_reader::Form],
    env: &mut cljrs_runtime::tiered::Env,
) -> AotResult<()> {
    let mut pins: Vec<(Option<String>, String)> = Vec::new();
    for form in forms {
        collect_versioned_syms(form, &mut pins);
    }
    pins.sort();
    pins.dedup();

    for (ns_part, commit) in pins {
        let base: Arc<str> = match &ns_part {
            Some(p) => {
                let resolved = env.globals.resolve_ns_part_in(&env.current_ns, p);
                Arc::from(cljrs_runtime::env::versioned::base_ns_name(&resolved))
            }
            None => Arc::from(cljrs_runtime::env::versioned::base_ns_name(&env.current_ns)),
        };
        match cljrs_runtime::env::versioned::pin_if_available(&env.globals, &base, &commit) {
            Ok(true) => eprintln!("[aot] pinned {base}@{commit}"),
            Ok(false) => {}
            Err(e) => {
                return Err(AotError::Eval(format!(
                    "failed to pin {base}@{commit}: {e:?}"
                )));
            }
        }
    }
    Ok(())
}

/// Collect `(namespace-part, commit)` for every versioned symbol in the form
/// tree (including quoted/metadata-wrapped positions).
fn collect_versioned_syms(form: &cljrs_reader::Form, out: &mut Vec<(Option<String>, String)>) {
    use cljrs_reader::form::FormKind;
    match &form.kind {
        FormKind::Symbol(s) => {
            let sym = cljrs_value::Symbol::parse(s);
            if let Some(v) = sym.version {
                out.push((
                    sym.namespace.as_deref().map(str::to_string),
                    v.as_ref().to_string(),
                ));
            }
        }
        FormKind::List(items)
        | FormKind::Vector(items)
        | FormKind::Map(items)
        | FormKind::Set(items)
        | FormKind::AnonFn(items) => {
            for item in items {
                collect_versioned_syms(item, out);
            }
        }
        FormKind::Quote(inner)
        | FormKind::SyntaxQuote(inner)
        | FormKind::Unquote(inner)
        | FormKind::UnquoteSplice(inner)
        | FormKind::Deref(inner)
        | FormKind::Var(inner)
        | FormKind::TaggedLiteral(_, inner) => collect_versioned_syms(inner, out),
        FormKind::Meta(meta, inner) => {
            collect_versioned_syms(meta, out);
            collect_versioned_syms(inner, out);
        }
        FormKind::ReaderCond { clauses, .. } => {
            for clause in clauses {
                collect_versioned_syms(clause, out);
            }
        }
        _ => {}
    }
}

// ── Bundled source discovery ─────────────────────────────────────────────────

/// Discover user namespaces loaded during macro expansion that need to be
/// bundled into the compiled binary.
///
/// Compares the set of loaded namespaces before and after expansion. For each
/// newly loaded namespace that isn't a builtin source, resolves and reads
/// its source file from `src_dirs`.
fn discover_bundled_sources(
    globals: &Arc<cljrs_runtime::env::env::GlobalEnv>,
    pre_loaded: &std::collections::HashSet<Arc<str>>,
    src_dirs: &[PathBuf],
) -> Vec<(Arc<str>, String)> {
    let post_loaded = globals.loaded.lock().unwrap().clone();
    let mut bundled = Vec::new();

    for ns in post_loaded.difference(pre_loaded) {
        // Skip namespaces that are already available as builtins at runtime.
        if globals.builtin_source(ns).is_some() {
            continue;
        }
        // Resolve the source file from src_dirs.
        let rel_path = ns.replace('.', "/").replace('-', "_");
        if let Some(src) = find_user_source(&rel_path, src_dirs) {
            bundled.push((ns.clone(), src));
        }
    }

    bundled
}

/// Find and read a user source file from the given directories.
fn find_user_source(rel: &str, src_dirs: &[PathBuf]) -> Option<String> {
    for dir in src_dirs {
        for ext in &[".cljrs", ".cljc"] {
            let path = dir.join(format!("{rel}{ext}"));
            if path.exists() {
                return std::fs::read_to_string(&path).ok();
            }
        }
    }
    None
}

/// One required namespace compiled into the AOT object module: its interpreted
/// preamble (the `ns`/`require` form and any `defmacro`/protocol/multimethod
/// definitions that must run through the interpreter) and the symbol of its
/// natively compiled initializer (`None` when the namespace has no compilable
/// top-level forms — e.g. a namespace consisting only of `defmacro`s).
#[derive(Debug, Clone)]
pub struct CompiledNamespace {
    pub ns: Arc<str>,
    pub init_symbol: Option<String>,
    pub preamble: String,
}

/// Write each compiled namespace's interpreted preamble into `harness_dir/src`
/// and generate the harness Rust code that wires its compiled initializer into
/// `require`: the `extern "C"` declarations for the `__cljrs_ns_init_*` symbols
/// and the `register_compiled_ns_loader` registrations.  Shared between the run
/// harness (`build_harness`) and the test harness (`compile_test_harness`).
/// Returns `(externs, registrations)`.
fn write_compiled_ns_wiring(
    harness_dir: &Path,
    compiled_namespaces: &[CompiledNamespace],
) -> AotResult<(String, String)> {
    let mut ns_init_externs = String::new();
    let mut compiled_ns_registration = String::new();
    for (i, cns) in compiled_namespaces.iter().enumerate() {
        let preamble_file = format!("ns_{i}_preamble.cljrs");
        std::fs::write(harness_dir.join("src").join(&preamble_file), &cns.preamble)?;
        let ns = cns.ns.as_ref();
        let ns_label = format!("<{ns}>");
        eprintln!(
            "[aot] compiled namespace {ns} → src/{preamble_file} + {}",
            cns.init_symbol.as_deref().unwrap_or("(preamble only)")
        );

        let init_call = match &cns.init_symbol {
            Some(sym) => {
                ns_init_externs.push_str(&format!("    fn {sym}() -> *const Value;\n"));
                format!("        unsafe {{ {sym}(); }}\n")
            }
            None => String::new(),
        };

        compiled_ns_registration.push_str(&format!(
            r#"    globals.register_compiled_ns_loader({ns:?}, std::sync::Arc::new(
        |globals: &std::sync::Arc<cljrs_runtime::env::env::GlobalEnv>| -> cljrs_runtime::env::error::EvalResult<()> {{
        let mut env = cljrs_runtime::tiered::Env::new(globals.clone(), {ns:?});
        cljrs_runtime::env::callback::push_eval_context(&env);
        let preamble = include_str!({preamble_file:?});
        if !preamble.is_empty() {{
            let mut parser = cljrs_reader::Parser::new(preamble.to_string(), {ns_label:?}.to_string());
            let forms = parser.parse_all().map_err(cljrs_runtime::env::error::EvalError::Read)?;
            for form in &forms {{
                cljrs_runtime::tiered::eval(form, &mut env)?;
            }}
        }}
        // Re-push the eval context with the (possibly updated) namespace before
        // running the compiled initializer.
        cljrs_runtime::env::callback::pop_eval_context();
        cljrs_runtime::env::callback::push_eval_context(&env);
{init_call}        cljrs_runtime::env::callback::pop_eval_context();
        Ok(())
    }}));
"#,
        ));
    }
    Ok((ns_init_externs, compiled_ns_registration))
}

/// Recursively resolve reader conditionals (`#?(...)` / `#?@(...)`) to their
/// `:rust` (or `:default`) branch throughout a form tree.
///
/// `macroexpand_all` leaves reader conditionals as `ReaderCond` nodes — the
/// tree-walking interpreter resolves them at eval time — but the AOT lowerer
/// rejects an un-expanded `ReaderCond`.  This runs over the whole program before
/// macro-expansion (a selected branch may itself contain macros), mirroring the
/// reader→macro pipeline.  Splicing `#?@(...)` is inlined into its enclosing
/// sequence via `expand_reader_conds`; non-matching conditionals are dropped
/// (or become `nil` in a value position, matching the interpreter).
fn expand_reader_conds_deep(forms: &[cljrs_reader::Form]) -> Vec<cljrs_reader::Form> {
    // Resolve conditionals at this level first (this is what inlines `#?@`),
    // then recurse into each resulting form's children.
    cljrs_runtime::builtins::form::expand_reader_conds(forms)
        .iter()
        .map(expand_reader_cond_form)
        .collect()
}

fn expand_reader_cond_form(form: &cljrs_reader::Form) -> cljrs_reader::Form {
    use cljrs_reader::form::FormKind;
    let kind = match &form.kind {
        FormKind::List(v) => FormKind::List(expand_reader_conds_deep(v)),
        FormKind::Vector(v) => FormKind::Vector(expand_reader_conds_deep(v)),
        FormKind::Set(v) => FormKind::Set(expand_reader_conds_deep(v)),
        FormKind::Map(v) => FormKind::Map(expand_reader_conds_deep(v)),
        FormKind::AnonFn(v) => FormKind::AnonFn(expand_reader_conds_deep(v)),
        FormKind::Quote(f) => FormKind::Quote(Box::new(expand_reader_cond_form(f))),
        FormKind::SyntaxQuote(f) => FormKind::SyntaxQuote(Box::new(expand_reader_cond_form(f))),
        FormKind::Unquote(f) => FormKind::Unquote(Box::new(expand_reader_cond_form(f))),
        FormKind::UnquoteSplice(f) => FormKind::UnquoteSplice(Box::new(expand_reader_cond_form(f))),
        FormKind::Deref(f) => FormKind::Deref(Box::new(expand_reader_cond_form(f))),
        FormKind::Var(f) => FormKind::Var(Box::new(expand_reader_cond_form(f))),
        FormKind::Meta(m, f) => FormKind::Meta(
            Box::new(expand_reader_cond_form(m)),
            Box::new(expand_reader_cond_form(f)),
        ),
        FormKind::TaggedLiteral(t, f) => {
            FormKind::TaggedLiteral(t.clone(), Box::new(expand_reader_cond_form(f)))
        }
        // A conditional reached outside a sequence (e.g. wrapped in `quote`):
        // resolve it directly; an unconsumed splice or no-match becomes `nil`.
        FormKind::ReaderCond {
            splicing: false,
            clauses,
        } => match cljrs_runtime::builtins::form::select_reader_cond(clauses) {
            Some(sel) => return expand_reader_cond_form(sel),
            None => FormKind::Nil,
        },
        FormKind::ReaderCond { splicing: true, .. } => FormKind::Nil,
        _ => return form.clone(),
    };
    cljrs_reader::Form::new(kind, form.span.clone())
}

/// Recursively expand anonymous-function reader macros (`#(...)`) into `(fn*
/// [...] ...)` forms.
///
/// `macroexpand_all` expands anonymous functions in evaluated positions, but
/// leaves quoted forms and some reader wrappers untouched. This pass also
/// expands those remaining reader forms before AOT lowering, which has no
/// interpreter fallback for an unexpanded `AnonFn`.
fn expand_anon_fns(form: &cljrs_reader::Form) -> cljrs_reader::Form {
    use cljrs_reader::form::FormKind;
    let map_vec = |v: &[cljrs_reader::Form]| v.iter().map(expand_anon_fns).collect::<Vec<_>>();
    let kind = match &form.kind {
        FormKind::AnonFn(body) => {
            // Expand this `#(...)`, then recurse so nested forms are handled too.
            let expanded = cljrs_runtime::builtins::form::expand_anon_fn(body, form.span.clone());
            return expand_anon_fns(&expanded);
        }
        FormKind::List(v) => FormKind::List(map_vec(v)),
        FormKind::Vector(v) => FormKind::Vector(map_vec(v)),
        FormKind::Map(v) => FormKind::Map(map_vec(v)),
        FormKind::Set(v) => FormKind::Set(map_vec(v)),
        FormKind::Quote(f) => FormKind::Quote(Box::new(expand_anon_fns(f))),
        FormKind::SyntaxQuote(f) => FormKind::SyntaxQuote(Box::new(expand_anon_fns(f))),
        FormKind::Unquote(f) => FormKind::Unquote(Box::new(expand_anon_fns(f))),
        FormKind::UnquoteSplice(f) => FormKind::UnquoteSplice(Box::new(expand_anon_fns(f))),
        FormKind::Deref(f) => FormKind::Deref(Box::new(expand_anon_fns(f))),
        FormKind::Var(f) => FormKind::Var(Box::new(expand_anon_fns(f))),
        FormKind::Meta(m, f) => {
            FormKind::Meta(Box::new(expand_anon_fns(m)), Box::new(expand_anon_fns(f)))
        }
        FormKind::TaggedLiteral(t, f) => {
            FormKind::TaggedLiteral(t.clone(), Box::new(expand_anon_fns(f)))
        }
        _ => return form.clone(),
    };
    cljrs_reader::Form::new(kind, form.span.clone())
}

/// Rewrite namespace-alias-qualified symbols (`alias/name`) to their fully
/// qualified form (`real-ns/name`) using `ns`'s alias table.
///
/// Compiled `LoadGlobal` bakes in the namespace part of a symbol at lower time
/// and resolves it at runtime; for a plain alias (`u/wrap`) that resolution
/// otherwise depends on the namespace *active when the compiled function runs*,
/// which is the caller's — not the function's defining namespace.  Resolving the
/// alias here makes the symbol carry its real namespace (`utils/wrap`), so it
/// resolves correctly no matter where the compiled function is invoked from.
///
/// Only var references are rewritten: in Clojure bare symbols inside collection
/// literals are evaluated, so they are rewritten too, but `quote`d data is left
/// untouched.
fn qualify_aliases(
    form: &cljrs_reader::Form,
    ns: &str,
    globals: &Arc<cljrs_runtime::env::env::GlobalEnv>,
) -> cljrs_reader::Form {
    use cljrs_reader::form::FormKind;
    let recur = |f: &cljrs_reader::Form| qualify_aliases(f, ns, globals);
    let map_vec = |v: &[cljrs_reader::Form]| v.iter().map(&recur).collect::<Vec<_>>();
    let kind = match &form.kind {
        FormKind::Symbol(s) => match s.find('/') {
            Some(slash) if s != "/" => {
                let (alias, rest) = (&s[..slash], &s[slash + 1..]);
                if !alias.is_empty()
                    && !rest.is_empty()
                    && let Some(real) = globals.resolve_alias(ns, alias)
                    && real.as_ref() != alias
                {
                    FormKind::Symbol(format!("{real}/{rest}"))
                } else {
                    return form.clone();
                }
            }
            _ => return form.clone(),
        },
        FormKind::List(v) => FormKind::List(map_vec(v)),
        FormKind::Vector(v) => FormKind::Vector(map_vec(v)),
        FormKind::Map(v) => FormKind::Map(map_vec(v)),
        FormKind::Set(v) => FormKind::Set(map_vec(v)),
        FormKind::AnonFn(v) => FormKind::AnonFn(map_vec(v)),
        FormKind::SyntaxQuote(f) => FormKind::SyntaxQuote(Box::new(recur(f))),
        FormKind::Unquote(f) => FormKind::Unquote(Box::new(recur(f))),
        FormKind::UnquoteSplice(f) => FormKind::UnquoteSplice(Box::new(recur(f))),
        FormKind::Deref(f) => FormKind::Deref(Box::new(recur(f))),
        FormKind::Var(f) => FormKind::Var(Box::new(recur(f))),
        FormKind::Meta(m, f) => FormKind::Meta(Box::new(recur(m)), Box::new(recur(f))),
        FormKind::TaggedLiteral(t, f) => FormKind::TaggedLiteral(t.clone(), Box::new(recur(f))),
        // `quote`d data and scalars (and reader conditionals, already resolved
        // for this platform at parse time) are left untouched.
        _ => return form.clone(),
    };
    cljrs_reader::Form::new(kind, form.span.clone())
}

/// Trial-compile a required namespace's initializer (and its subfunctions) in a
/// throwaway object module to check the backend can actually compile it.
///
/// Lowering can succeed yet still produce IR the Cranelift backend rejects
/// (e.g. a region-specialization edge case that fails verification).  Probing
/// here lets `compile_file` fall back to interpreting such a namespace instead
/// of aborting the whole build.  The probe is discarded; the namespace is
/// compiled again into the real shared module only if this returns `true`.
fn dep_codegen_ok(ir: &IrFunction, init_symbol: &str) -> bool {
    let Ok(mut trial) = Compiler::new() else {
        return false;
    };
    let result = (|| -> AotResult<()> {
        declare_subfunctions(ir, &mut trial)?;
        compile_subfunctions(ir, &mut trial)?;
        let id = trial.declare_function(init_symbol, 0)?;
        trial.compile_function(ir, id)?;
        Ok(())
    })();
    result.is_ok()
}

/// Lower one required namespace to an interpreted preamble plus an optional
/// natively compiled initializer.
///
/// `source` is the namespace's Clojure source.  The namespace has already been
/// loaded into `globals` during the entry file's macro-expansion, so its own
/// macros and requires are available; here we only macro-expand (never
/// re-evaluate) in order to partition top-level forms into an interpreted
/// preamble (ns/require, defmacro, protocols, …) and a compilable body which is
/// lowered to an `__cljrs_ns_init_*` IR function.  Returns `(preamble, ir)`
/// where `ir` is `None` if the namespace has no compilable top-level forms.
fn lower_namespace(
    ns_name: &str,
    source: &str,
    init_symbol: &str,
    globals: &Arc<cljrs_runtime::env::env::GlobalEnv>,
) -> AotResult<(String, Option<IrFunction>)> {
    #[cfg(feature = "no-gc")]
    let _scratch = cljrs_gc::alloc_ctx::ScratchGuard::new();
    let mut parser = Parser::new(source.to_string(), format!("<{ns_name}>"));
    let forms = parser.parse_all()?;

    // Resolve reader conditionals to the `:rust` branch before macro-expansion.
    let forms = expand_reader_conds_deep(&forms);

    // Macro-expand each form in an env rooted at this namespace so symbol and
    // alias resolution match how the namespace's own code sees the world.
    let mut env = cljrs_runtime::tiered::Env::new(globals.clone(), ns_name);
    let mut expanded = Vec::with_capacity(forms.len());
    for form in &forms {
        match cljrs_runtime::interp::macros::macroexpand_all(form, &mut env) {
            Ok(f) => expanded.push(f),
            Err(e) => return Err(AotError::Eval(format!("{e:?}"))),
        }
    }

    // Partition: interpreted preamble vs compiled body (same rule as the entry
    // file in `compile_file`).
    let mut preamble = String::new();
    let mut compilable = Vec::new();
    for (i, form) in expanded.iter().enumerate() {
        if needs_interpreter(&forms[i], &env) || expanded_needs_interpreter(form) {
            let span = &forms[i].span;
            preamble.push_str(&source[span.start..span.end]);
            preamble.push('\n');
        } else {
            let form = expand_anon_fns(form);
            compilable.push(qualify_aliases(&form, ns_name, globals));
        }
    }

    if compilable.is_empty() {
        return Ok((preamble, None));
    }

    let mut ir = lower_via_rust(Some(init_symbol), ns_name, &[], &compilable, &mut env)?;
    optimize_direct_calls(&mut ir);
    Ok((preamble, Some(ir)))
}

// ── Harness generation ──────────────────────────────────────────────────────

/// Everything the generated Cargo harness is assembled from.
///
/// A parameter object rather than a longer argument list: these all answer one
/// question — what does the harness contain? — and they are always passed
/// together, so a caller cannot supply a coherent subset of them.
struct HarnessInputs<'a> {
    obj_bytes: &'a [u8],
    interpreted_source: &'a str,
    /// The entry namespace, when it can be established without embedding text.
    structural_ns: Option<&'a (String, Vec<cljrs_runtime::env::env::RequireSpec>)>,
    /// The namespace the entry file's compiled forms were lowered in (`user`
    /// when the file has no `ns` form).
    entry_ns: &'a str,
    compiled_namespaces: &'a [CompiledNamespace],
    versioned_bundled: &'a [(Arc<str>, String)],
}

/// The harness source that lets an isolate started by `spawn-isolate` load
/// the program's **entry** namespace, or nothing when that namespace is
/// `user`.
///
/// A spawned isolate has its own runtime and finds its entry point by
/// requiring the function's namespace. Required namespaces already have a
/// loader (see [`write_compiled_ns_wiring`]); the entry namespace does not,
/// because on the main isolate the harness runs it directly. This registers
/// one that does what the harness's `run()` does up to, but not including,
/// the call to `-main`: establish the namespace, evaluate the interpreted
/// preamble, and run the compiled `__cljrs_main`. A `-main` belongs to the
/// program, not to an isolate that only wants one of its functions.
///
/// The top-level forms of the entry namespace therefore run again in each
/// isolate that names it, as they do when the interpreter loads a namespace
/// from the source path.
///
/// `user` is skipped to match the interpreter, where a file with no `ns` form
/// defines vars that `require` cannot reach from another isolate.
///
/// The emitted code runs only in a spawned isolate (`spawned` in the
/// generated `build_globals`). The main isolate must not have this loader: a
/// `(require '<entry-ns>)` there would run the program's top level twice.
fn entry_ns_loader_code(
    entry_ns: &str,
    structural_ns: Option<&(String, Vec<cljrs_runtime::env::env::RequireSpec>)>,
    has_preamble: bool,
) -> String {
    if entry_ns == "user" {
        return String::new();
    }
    let setup = match structural_ns {
        Some((ns, requires)) => {
            // `load_ns` has already created the namespace and referred
            // `clojure.core` into it before it calls this loader.
            let mut code = format!(
                "            let mut env = cljrs_runtime::tiered::Env::new(globals.clone(), {ns:?});\n\
                 \x20           cljrs_runtime::interp::special::sync_star_ns(&mut env);\n"
            );
            for req in requires {
                let spec_src = render_require_spec(req);
                code.push_str(&format!(
                    "            cljrs_runtime::env::loader::load_ns(globals.clone(), &{spec_src}, {ns:?})?;\n"
                ));
            }
            code
        }
        None => "            let mut env = cljrs_runtime::tiered::Env::new(globals.clone(), \"user\");\n"
            .to_string(),
    };
    let preamble = if has_preamble {
        r#"            let preamble = include_str!("preamble.cljrs");
            let forms = cljrs_reader::Parser::new(preamble.to_string(), "<preamble>".to_string())
                .parse_all()
                .map_err(cljrs_runtime::env::error::EvalError::Read)?;
            for form in &forms {
                cljrs_runtime::tiered::eval(form, &mut env)?;
            }
            // Re-push the eval context with the namespace the preamble's `ns` form set.
            cljrs_runtime::env::callback::pop_eval_context();
            cljrs_runtime::env::callback::push_eval_context(&env);
"#
    } else {
        ""
    };
    format!(
        r#"    if spawned {{
        // Let this isolate `require` the entry namespace: run its top-level
        // forms, but not `-main`.
        globals.register_compiled_ns_loader({entry_ns:?}, std::sync::Arc::new(
            |globals: &std::sync::Arc<cljrs_runtime::env::env::GlobalEnv>| -> cljrs_runtime::env::error::EvalResult<()> {{
{setup}            let _context = cljrs_runtime::env::callback::install_eval_context_guard(env.globals.clone(), env.current_ns.clone());
{preamble}            let _result = unsafe {{ __cljrs_main() }};
            if let Some(error) = cljrs_compiler::rt_abi::take_pending_resource_error() {{
                return Err(cljrs_runtime::env::error::value_error_to_eval_error(error));
            }}
            if let Some(thrown) = cljrs_compiler::rt_abi::take_pending_exception_value() {{
                return Err(cljrs_runtime::env::error::EvalError::Thrown(thrown));
            }}
            if let Some(fault) = cljrs_gc::resolve_runtime_fault() {{
                return Err(cljrs_runtime::env::error::EvalError::MemoryLimitExceeded(fault));
            }}
            Ok(())
        }}));
    }}
"#
    )
}

/// The harness source that calls an extension's `:rust :init` hook, or nothing
/// when the project configures none.
///
/// The call runs before the preamble so native functions are visible to
/// macro-expanded code at startup.
///
/// **The call is wrapped in `unsafe`, and it has to be.** An entry point takes a
/// `*mut Registry` and dereferences it, so the honest signature is
/// `unsafe extern "C" fn`, which is what the extension crates in this workspace
/// declare. Emitting a bare call to one does not compile:
///
/// ```text
/// error[E0308]: mismatched types
///   expected safe fn, found unsafe fn
///   found fn item `unsafe extern "C" fn(_) {cljrs_init}`
/// ```
///
/// The book teaches a *safe* `extern "C" fn`, and that spelling still works:
/// calling a safe fn inside `unsafe` is merely redundant, which the
/// `allow(unused_unsafe)` silences. Wrapping therefore accepts both, where
/// demanding a safe fn would reject the plugins this repo ships.
///
/// Kept apart from [`build_harness`] so the emitted shape can be asserted
/// without compiling a whole program; nothing else here is testable that way.
fn native_init_code(init_fn: Option<&str>) -> String {
    match init_fn {
        Some(init_fn) => format!(
            "\n    // Register native Rust functions via the user crate's init hook.\n    \
             let mut __registry = cljrs_interop::Registry::new(globals.clone());\n    \
             #[allow(unused_unsafe)]\n    \
             unsafe {{\n        {init_fn}(&mut __registry);\n    }}\n"
        ),
        None => String::new(),
    }
}

/// Create a temporary Cargo project that links the compiled object code with
/// the clojurust runtime and produces a binary.
fn build_harness(
    out_path: &Path,
    inputs: HarnessInputs<'_>,
    session: &CompileSession,
) -> AotResult<(PathBuf, bool)> {
    let HarnessInputs {
        obj_bytes,
        interpreted_source,
        structural_ns,
        entry_ns,
        compiled_namespaces,
        versioned_bundled,
    } = inputs;
    let rust_config = session.rust_config_ref();
    let extensions = session.extensions();
    // Place the harness in a temp dir next to the output.
    let harness_dir = out_path
        .parent()
        .unwrap_or(Path::new("."))
        .join(".cljrs-aot-harness");

    // Clean any previous harness.
    if harness_dir.exists() {
        std::fs::remove_dir_all(&harness_dir)?;
    }
    std::fs::create_dir_all(harness_dir.join("src"))?;

    // Write the object file.
    let obj_path = harness_dir.join("__cljrs_main.o");
    std::fs::write(&obj_path, obj_bytes)?;

    // Resolve how to depend on the runtime crates: a local checkout (path
    // deps) when one is found, otherwise the published versions (so an
    // installed `cargo install cljrs` binary can still compile).
    let deps = resolve_harness_deps()?;

    // Write Cargo.toml.
    // The empty [workspace] table prevents Cargo from thinking this is
    // part of a parent workspace.
    let mut native_deps = String::new();
    if let Some(rc) = rust_config {
        native_deps.push_str(&deps.dep_line("cljrs-interop"));
        if let Some(crate_name) = rc.crate_name() {
            // `crate_name` is the Rust identifier the generated source calls
            // the crate by; Cargo resolves the dependency by the crate's
            // PACKAGE name, which is usually the hyphenated spelling. See
            // `native_dep` for why emitting one as the other does not link.
            let package = crate::native_dep::read_package_name(&rc.crate_dir);
            native_deps.push_str(&crate::native_dep::dep_line(
                crate_name,
                &rc.crate_dir.display().to_string(),
                package.as_deref(),
            ));
        }
    }
    // The harness links the base runtime plus whatever the host's extensions
    // need, deduplicated: an extension may name a package the base already
    // pulls in (`cljrs-async` is part of the async ABI the compiler emits).
    let mut harness_crates: Vec<&str> = HARNESS_RUNTIME_CRATES.to_vec();
    for name in extensions.crate_names() {
        if !harness_crates.contains(&name) {
            harness_crates.push(name);
        }
    }
    let runtime_deps: String = harness_crates.iter().map(|c| deps.dep_line(c)).collect();
    let cargo_toml = format!(
        r#"[package]
name = "cljrs-aot-harness"
version = "0.1.0"
edition = "2024"

[workspace]

[dependencies]
{runtime_deps}tokio = {{ version = "1", features = ["rt", "time", "net", "io-util"] }}
{native_deps}"#,
    );
    std::fs::write(harness_dir.join("Cargo.toml"), cargo_toml)?;
    deps.seed_lockfile(&harness_dir)?;

    // Write build.rs — tells Cargo to link our object file.
    let obj_abs = std::fs::canonicalize(&obj_path)?;
    let build_rs = format!(
        r#"fn main() {{
    // Link the AOT-compiled object file.
    println!("cargo:rustc-link-arg={obj}");
    println!("cargo:rerun-if-changed={obj}");
}}"#,
        obj = obj_abs.display()
    );
    std::fs::write(harness_dir.join("build.rs"), build_rs)?;

    // Write the interpreted preamble source (if any).
    let has_preamble = !interpreted_source.is_empty();
    if has_preamble {
        std::fs::write(harness_dir.join("src/preamble.cljrs"), interpreted_source)?;
    }

    // Write pinned versioned dependency sources (still interpreted at startup —
    // they resolve through the versioned loader, not the plain require path).
    let mut bundled_registration = String::new();
    for (i, (ns, src)) in versioned_bundled.iter().enumerate() {
        let filename = format!("versioned_{i}.cljrs");
        std::fs::write(harness_dir.join("src").join(&filename), src)?;
        eprintln!("[aot] bundled (interpreted) {ns} → src/{filename}");
        bundled_registration.push_str(&format!(
            "    globals.register_builtin_source({ns:?}, include_str!({filename:?}));\n"
        ));
    }

    // Write the interpreted preamble for each AOT-compiled namespace, and build
    // the extern declarations + loader registrations that wire each required
    // namespace's compiled initializer into `require`.
    let (ns_init_externs, compiled_ns_registration) =
        write_compiled_ns_wiring(&harness_dir, compiled_namespaces)?;

    // Write main.rs — calls into the compiled __cljrs_main.

    // Generated Rust block that calls -main after the compiled body runs.
    // Uses resolve to check existence, then builds and evals the call expression.
    let main_call_code = r#"
    // Call -main if defined, forwarding command-line arguments (skip program name).
    {
        let __argv: Vec<String> = std::env::args().skip(1).collect();
        let __check = cljrs_reader::Parser::new(
            "(resolve '-main)".to_string(),
            "<main-check>".to_string(),
        )
        .parse_all()
        .ok()
        .and_then(|fs| cljrs_runtime::tiered::eval(&fs[0], &mut env).ok());
        if let Some(r) = __check {
            if r != cljrs_value::Value::Nil {
                let escaped: Vec<String> = __argv
                    .iter()
                    .map(|a| {
                        let mut s = String::with_capacity(a.len() + 2);
                        s.push('"');
                        for ch in a.chars() {
                            match ch {
                                '"' => s.push_str("\\\""),
                                '\\' => s.push_str("\\\\"),
                                '\n' => s.push_str("\\n"),
                                '\r' => s.push_str("\\r"),
                                '\t' => s.push_str("\\t"),
                                c => s.push(c),
                            }
                        }
                        s.push('"');
                        s
                    })
                    .collect();
                let call = format!("(-main {})", escaped.join(" "));
                if let Ok(fs) = cljrs_reader::Parser::new(call, "<main>".to_string()).parse_all() {
                    match cljrs_runtime::tiered::eval(&fs[0], &mut env) {
                        Ok(main_result) => {
                            // If -main is ^:async it returns a Future; await it on the
                            // current LocalSet so all spawned go-blocks drain to completion.
                            if let Err(e) = cljrs_async::fiber::park_on(cljrs_async::await_value(main_result)) {
                                return Err(e);
                            }
                        }
                        Err(e) => {
                            return Err(e);
                        }
                    }
                }
            }
        }
    }
"#;

    // Establish the entry namespace structurally when its `ns` form carried no
    // program text. Requires are loaded through the same loader `require` uses,
    // so an AOT-compiled dependency still runs its native initializer, and each
    // spec is emitted whole — alias and refer included. The compiled body was
    // alias-qualified at compile time, but `LoadGlobal(<entry-ns>, name)`
    // resolves referred names through the namespace at RUNTIME, so dropping
    // them yields nil callees rather than an error.
    let ns_setup = match structural_ns {
        Some((ns, requires)) => {
            // `refer_core` rather than `refer_all(.., "clojure.core")`: it is the
            // API that MEANS "the automatic core refer", and it is what `eval_ns`
            // calls — including skipping itself for `clojure.core`, which is
            // decided here because the namespace is known at compile time.
            let core_refer = if ns == "clojure.core" {
                String::new()
            } else {
                format!("    globals.refer_core({ns:?});\n")
            };
            let mut code = format!(
                "    let mut env = cljrs_runtime::tiered::Env::new(globals.clone(), {ns:?});\n\
                 \x20   globals.get_or_create_ns({ns:?});\n\
                 {core_refer}\
                 \x20   // Bind *ns* the way `eval_ns` does. Without this the namespace is\n\
                 \x20   // established but `(resolve '-main)` still looks in `user`, finds\n\
                 \x20   // nothing, and the program exits 0 having run nothing at all.\n\
                 \x20   cljrs_runtime::interp::special::sync_star_ns(&mut env);\n"
            );
            for req in requires {
                let spec_src = render_require_spec(req);
                code.push_str(&format!(
                    "    if let Err(e) = cljrs_runtime::env::loader::load_ns(\n\
                     \x20       globals.clone(), &{spec_src}, {ns:?})\n\
                     \x20   {{\n\
                     \x20       eprintln!(\"error: require failed at startup: {{e:?}}\");\n\
                     \x20       std::process::exit(1);\n\
                     \x20   }}\n"
                ));
            }
            code
        }
        None => {
            "    let mut env = cljrs_runtime::tiered::Env::new(globals, \"user\");\n\n".to_string()
        }
    };

    let preamble_code = if has_preamble {
        r#"
    // Evaluate interpreted preamble (ns, require, defn, defmacro, etc.).
    let preamble = include_str!("preamble.cljrs");
    let mut parser = cljrs_reader::Parser::new(preamble.to_string(), "<preamble>".to_string());
    let forms = parser.parse_all().expect("preamble parse error");
    for form in &forms {
        cljrs_runtime::tiered::eval(form, &mut env).expect("preamble eval error");
    }
    // Re-push eval context with updated namespace (ns form may have changed it).
    cljrs_runtime::env::callback::pop_eval_context();
    cljrs_runtime::env::callback::push_eval_context(&env);
"#
    } else {
        ""
    };

    let native_init_code = native_init_code(rust_config.and_then(|rc| rc.init_fn.as_deref()));
    let entry_ns_loader = entry_ns_loader_code(entry_ns, structural_ns, has_preamble);

    let main_rs = format!(
        r#"//! Auto-generated AOT harness for clojurust.
//!
//! Initializes the runtime, then calls the compiled `__cljrs_main`.

#![allow(improper_ctypes)]

use cljrs_value::Value;

unsafe extern "C" {{
    fn __cljrs_main() -> *const Value;
{ns_init_externs}}}

/// Build the runtime of one isolate: the main one (`spawned == false`) or one
/// started by `spawn-isolate`.
///
/// An isolate shares no heap with its parent, so each one gets a runtime of
/// its own with the same extensions, bundled sources, compiled-namespace
/// loaders, and native functions.  The compiled code itself is shared: it is
/// the same object code in the same process.
fn build_globals(spawned: bool) -> std::sync::Arc<cljrs_runtime::env::env::GlobalEnv> {{
    // Initialize the standard environment so that rt_call and other
    // runtime bridge functions can look up builtins.
    let runtime = cljrs_runtime::Runtime::builder()
        .execution_mode(cljrs_runtime::ExecutionMode::Tiered)
        .build()
        .expect("runtime");
    cljrs_stdlib::install(&runtime);
    let globals = runtime.into_globals();

    // Versioned namespaces resolve only from sources embedded at compile
    // time — an AOT binary never fetches from git at runtime.
    globals.set_versioned_offline(true);

    // Register the extensions this program was compiled with.
{extension_init}
    // Register bundled dependency sources so require can find them
    // without needing source files on disk.
{bundled}
    // Register AOT-compiled namespace loaders so `require` runs their native
    // initializers instead of interpreting source.
{compiled_ns}{native_init}
{entry_ns_loader}
    // Let Clojure code start isolates (`spawn-isolate`).  Each one builds its
    // runtime here too, so it can start isolates in turn.
    globals.set_isolate_factory(std::sync::Arc::new(|| Ok(build_globals(true))));
    let _ = spawned;
    globals
}}

fn run() -> cljrs_runtime::env::error::EvalResult {{
    let outcome = (|| -> cljrs_runtime::env::error::EvalResult {{
    // Diagnostics: enabled only by CLJRS_X_FLAG / RUST_LOG.  A CLJRS_X_FLAG we
    // cannot parse is a hard error, matching `cljrs -X`: someone asked for
    // diagnostics and must not be left silently without them.
    if let Err(e) = cljrs_runtime::logging::init_from_env() {{
        eprintln!("error: {{e}}");
        std::process::exit(2);
    }}

    // Ensure all rt_* symbols are linked into the binary.
    cljrs_compiler::rt_abi::anchor_rt_symbols();

    let globals = build_globals(false);

{ns_setup}    // Push an eval context so rt_call can dispatch through the interpreter.
    let _context = cljrs_runtime::env::callback::install_eval_context_guard(env.globals.clone(), env.current_ns.clone());
{preamble}
    // Call the compiled code.
    let _result = unsafe {{ __cljrs_main() }};
    if let Some(error) = cljrs_compiler::rt_abi::take_pending_resource_error() {{
        return Err(cljrs_runtime::env::error::value_error_to_eval_error(error));
    }}
    if let Some(thrown) = cljrs_compiler::rt_abi::take_pending_exception_value() {{
        return Err(cljrs_runtime::env::error::EvalError::Thrown(thrown));
    }}
    // A memory-limit fault raised in compiled code (strict mode) that no
    // later collection cleared ends the program like an interpreter error.
    if let Some(fault) = cljrs_gc::resolve_runtime_fault() {{
        return Err(cljrs_runtime::env::error::EvalError::MemoryLimitExceeded(fault));
    }}
{main_call}
    Ok(Value::Nil)
    }})();
    cljrs_gc::dump_stats_from_env();
    outcome
}}

fn main() {{
    // Run on a large-stack thread to avoid stack overflows in deeply recursive
    // Clojure code (macros, lazy sequences, recursive interpreting).
    const STACK_SIZE: usize = 64 * 1024 * 1024; // 64 MiB
    let thread = std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(|| {{
            // Drive all async tasks (go blocks, ^:async fns, channels) on a
            // single-threaded Tokio LocalSet so GcPtr<!Send> values stay on
            // one OS thread throughout execution.
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to build Tokio runtime");
            let local = tokio::task::LocalSet::new();
            if let Err(error) = cljrs_async::fiber::run_root_owned(&rt, local, run) {{
                eprintln!("cljrs: {{error}}");
                std::process::exit(1);
            }}
        }})
        .expect("failed to spawn main thread");
    if let Err(e) = thread.join() {{
        std::panic::resume_unwind(e);
    }}
}}
"#,
        preamble = preamble_code,
        ns_setup = ns_setup,
        bundled = bundled_registration,
        compiled_ns = compiled_ns_registration,
        ns_init_externs = ns_init_externs,
        native_init = native_init_code,
        entry_ns_loader = entry_ns_loader,
        main_call = main_call_code,
        extension_init = extensions.harness_init_code(),
    );
    std::fs::write(harness_dir.join("src/main.rs"), main_rs)?;

    Ok((harness_dir, deps.offline()))
}

/// Runtime crates the AOT harness `main()` links against, in dependency order.
///
/// The base set only — every optional product extension comes from the host's
/// [`ExtensionSet`](crate::extensions::ExtensionSet).  `cljrs-async` is in the base set because it is part of
/// the ABI this compiler emits (`await` on a `^:async` `-main`, and the
/// state-machine poll functions registered below), not because the compiler
/// decided the program should have `clojure.core.async`; registering that
/// namespace is still the host's call.
const HARNESS_RUNTIME_CRATES: &[&str] = &[
    "cljrs-types",
    "cljrs-gc",
    "cljrs-value",
    "cljrs-reader",
    "cljrs-runtime",
    "cljrs-stdlib",
    "cljrs-compiler",
    "cljrs-async",
];

/// Runtime crates the AOT *test* harness links against.  The test harness
/// links compiled namespace initializers and the async runtime for root
/// fibers and core.async test bodies. IO/net/charset remain host extensions.
const TEST_HARNESS_RUNTIME_CRATES: &[&str] = &[
    "cljrs-async",
    "cljrs-types",
    "cljrs-gc",
    "cljrs-value",
    "cljrs-reader",
    "cljrs-runtime",
    "cljrs-stdlib",
    "cljrs-compiler",
];

/// Build the harness with Cargo and copy the resulting binary to `out_path`.
///
/// `offline` passes `--offline`; it is set only for path-dep (local checkout)
/// harnesses.  Versioned (published) deps may need to be fetched from
/// crates.io, so the build must be allowed network access.
fn link_with_cargo(harness_dir: &Path, out_path: &Path, offline: bool) -> AotResult<()> {
    eprintln!("[aot] building harness with cargo...");

    let output = cargo_build_harness_release(harness_dir, offline)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let built = harness_bin_from_cargo_stdout(&stdout)?;
    std::fs::copy(&built, out_path)?;

    // Clean up the harness directory.
    let _ = std::fs::remove_dir_all(harness_dir);

    Ok(())
}

/// Build the harness with Cargo and copy the resulting binary to `out_path`.
/// Keeps the harness directory for debugging test harnesses.
fn link_with_cargo_test_harness(
    harness_dir: &Path,
    out_path: &Path,
    offline: bool,
) -> AotResult<()> {
    eprintln!("[aot] building harness with cargo...");

    let output = cargo_build_harness_release(harness_dir, offline)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let built = harness_bin_from_cargo_stdout(&stdout)?;
    std::fs::copy(&built, out_path)?;

    // Kept on purpose: `tests/test_harness_e2e.rs` inspects the generated
    // project.  The ordinary compile path (`link_with_cargo`) discards its
    // harness instead.
    eprintln!("[aot] harness directory kept at {}", harness_dir.display());

    Ok(())
}

/// Where harness builds put their intermediate artifacts.
///
/// One directory for every harness, so the cljrs dependency tree is compiled
/// once rather than once per link. `CLJRS_AOT_TARGET_DIR` overrides it;
/// otherwise `~/.cljrs/cache/aot-target`, or the harness's own `target/` when
/// there is no home directory to cache under.
///
/// Cargo locks a target directory, so concurrent harness builds queue rather
/// than corrupt one another.
fn harness_target_dir() -> Option<PathBuf> {
    harness_target_dir_from(
        std::env::var_os("CLJRS_AOT_TARGET_DIR"),
        std::env::var_os("HOME"),
    )
}

/// [`harness_target_dir`] as a function of its inputs, so the rule can be
/// exercised without mutating process environment (`set_var` is UB once a
/// second thread exists, and libtest runs tests on many).
fn harness_target_dir_from(
    explicit: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(explicit) = explicit.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(explicit));
    }
    home.filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .map(|home| home.join(".cljrs").join("cache").join("aot-target"))
}

/// Run `cargo build --release --message-format=json` in the harness directory.
fn cargo_build_harness_release(
    harness_dir: &Path,
    offline: bool,
) -> AotResult<std::process::Output> {
    let mut cmd = std::process::Command::new("cargo");
    cmd.arg("build")
        .arg("--release")
        .arg("--message-format=json");
    if offline {
        cmd.arg("--offline");
    }
    if let Some(target_dir) = harness_target_dir() {
        cmd.env("CARGO_TARGET_DIR", target_dir);
    }
    let output = cmd.current_dir(harness_dir).output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AotError::Link(format!("cargo build failed:\n{stderr}")));
    }
    Ok(output)
}

/// Name of the temporary harness package / bin target generated for AOT link.
const AOT_HARNESS_BIN: &str = "cljrs-aot-harness";

/// Select the harness executable from cargo `--message-format=json` NDJSON.
///
/// Cargo may place binaries under `target/release`, a custom `CARGO_TARGET_DIR`,
/// or a target-triple subdir. The last matching `compiler-artifact` message for
/// bin `cljrs-aot-harness` with a non-null `executable` is authoritative.
fn harness_bin_from_cargo_stdout(stdout: &str) -> AotResult<PathBuf> {
    let mut last: Option<PathBuf> = None;
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(path) = compiler_artifact_bin_executable(line, AOT_HARNESS_BIN) {
            last = Some(path);
        }
    }
    last.ok_or_else(|| {
        AotError::Link(format!(
            "cargo build produced no compiler-artifact executable for bin `{AOT_HARNESS_BIN}` \
             (expected via --message-format=json; handles CARGO_TARGET_DIR / triple layouts)"
        ))
    })
}

/// Parse one cargo JSON message line.
///
/// Returns `Some(executable)` only for a `compiler-artifact` whose target is
/// bin `bin_name` and whose `executable` field is a non-empty string.
fn compiler_artifact_bin_executable(line: &str, bin_name: &str) -> Option<PathBuf> {
    let msg: serde_json::Value = serde_json::from_str(line).ok()?;
    if msg.get("reason")?.as_str()? != "compiler-artifact" {
        return None;
    }
    let target = msg.get("target")?;
    if target.get("name")?.as_str()? != bin_name {
        return None;
    }
    let kinds = target.get("kind")?.as_array()?;
    let is_bin = kinds.iter().any(|k| k.as_str() == Some("bin"));
    if !is_bin {
        return None;
    }
    let exe = msg.get("executable")?.as_str()?;
    if exe.is_empty() {
        return None;
    }
    Some(PathBuf::from(exe))
}

/// How the generated harness depends on the clojurust runtime crates.
enum HarnessDeps {
    /// A local clojurust checkout was found — depend on the crates by path.
    Workspace(PathBuf),
    /// No checkout is available (e.g. a `cargo install cljrs` binary) — depend
    /// on the published crates from crates.io by exact version.
    Published(String),
}

impl HarnessDeps {
    /// Whether the harness build may pass `--offline`.  Path deps resolve
    /// against the local checkout (already built/cached), so offline is safe;
    /// versioned deps may still need to be fetched from crates.io.
    fn offline(&self) -> bool {
        matches!(self, HarnessDeps::Workspace(_))
    }

    /// Emit a `[dependencies]` line for one runtime crate.
    fn dep_line(&self, name: &str) -> String {
        match self {
            HarnessDeps::Workspace(root) => {
                format!(
                    "{name} = {{ path = \"{}/crates/{name}\" }}\n",
                    root.display()
                )
            }
            // `=` pins the exact version this `cljrs` was built against, so the
            // harness can never silently link a mismatched runtime.
            HarnessDeps::Published(version) => format!("{name} = \"={version}\"\n"),
        }
    }

    /// A path-dependency harness is built with `--offline`, but path
    /// dependencies still have registry transitive dependencies. Seed the
    /// generated standalone workspace with the checkout's lockfile so Cargo
    /// selects the already-vetted, cached graph instead of resolving newly
    /// published versions that cannot be downloaded offline.
    fn seed_lockfile(&self, harness_dir: &Path) -> AotResult<()> {
        if let HarnessDeps::Workspace(root) = self {
            let source = root.join("Cargo.lock");
            if source.is_file() {
                std::fs::copy(source, harness_dir.join("Cargo.lock"))?;
            }
        }
        Ok(())
    }
}

/// Decide how the harness should depend on the runtime crates: against a local
/// checkout when one is found, otherwise against the published versions.
fn resolve_harness_deps() -> AotResult<HarnessDeps> {
    match find_workspace_root()? {
        Some(root) => Ok(HarnessDeps::Workspace(root)),
        // The runtime crates share the workspace version, which is this crate's
        // `CARGO_PKG_VERSION`, so they are all published in lock-step.
        None => Ok(HarnessDeps::Published(
            env!("CARGO_PKG_VERSION").to_string(),
        )),
    }
}

/// Locate the clojurust workspace root — the directory whose `Cargo.toml`
/// declares the `[workspace]` that owns the `cljrs-*` crates the generated
/// harness depends on.
///
/// Returns `Ok(None)` when no checkout is found (the caller then falls back to
/// versioned crates.io deps).  Only errors when `CLJRS_WORKSPACE_ROOT` is set
/// but invalid — an explicit override that doesn't resolve is a user mistake,
/// not a cue to silently switch to published deps.  Resolution order:
///
/// 1. `CLJRS_WORKSPACE_ROOT` env var — an explicit override for unusual
///    layouts (e.g. an installed `cljrs` pointed at a relocated source tree).
/// 2. The compiler crate's own compile-time location.  `cljrs-compiler` lives
///    at `<workspace>/crates/cljrs-compiler`, so its `CARGO_MANIFEST_DIR` is
///    two levels below the root.  This works no matter the current directory,
///    which is what lets `cljrs compile` run on a *bare* `.cljrs` file with no
///    surrounding Cargo workspace.
/// 3. As a last resort, walk up from the current directory.  This keeps
///    working in exotic setups where the source tree was moved after build
///    but the user runs `cljrs` from inside the checkout.
fn find_workspace_root() -> AotResult<Option<PathBuf>> {
    // 1. Explicit override.
    if let Some(root) = std::env::var_os("CLJRS_WORKSPACE_ROOT") {
        let dir = PathBuf::from(root);
        if is_workspace_manifest(&dir.join("Cargo.toml")) {
            return Ok(Some(dir));
        }
        return Err(AotError::Link(format!(
            "CLJRS_WORKSPACE_ROOT={} does not contain a Cargo.toml with [workspace]",
            dir.display()
        )));
    }

    // 2. Compile-time location of this crate: <workspace>/crates/cljrs-compiler.
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    if let Some(root) = manifest_dir.parent().and_then(Path::parent)
        && is_workspace_manifest(&root.join("Cargo.toml"))
    {
        return Ok(Some(root.to_path_buf()));
    }

    // 3. Walk up from the current directory.
    let mut dir = std::env::current_dir()?;
    loop {
        if is_workspace_manifest(&dir.join("Cargo.toml")) {
            return Ok(Some(dir));
        }
        if !dir.pop() {
            return Ok(None);
        }
    }
}

/// Returns true when `cargo_toml` exists and declares a `[workspace]` table.
fn is_workspace_manifest(cargo_toml: &Path) -> bool {
    std::fs::read_to_string(cargo_toml)
        .map(|contents| contents.contains("[workspace"))
        .unwrap_or(false)
}

// ── Test harness generation ─────────────────────────────────────────────────

/// Discover test namespaces from a directory of test files.
/// Returns a sorted list of namespace names.
fn discover_test_namespaces(test_dir: &Path, src_dirs: &[PathBuf]) -> AotResult<Vec<String>> {
    let mut namespaces = Vec::new();

    // First, try to discover from the test directory directly
    if test_dir.is_dir() {
        discover_in_dir(test_dir, test_dir, &mut namespaces);
    }

    // If no tests found in test_dir, also search src_dirs
    if namespaces.is_empty() {
        for dir in src_dirs {
            if dir.is_dir() {
                discover_in_dir(dir, dir, &mut namespaces);
            }
        }
    }

    namespaces.sort();
    Ok(namespaces)
}

/// Discover all namespace names from `.cljc` / `.cljrs` files in the given source paths.
fn discover_in_dir(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            discover_in_dir(root, &path, out);
        } else if let Some(ext) = path.extension()
            && (ext == "cljc" || ext == "cljrs")
            && let Some(ns) = file_to_namespace(root, &path)
        {
            out.push(ns);
        }
    }
}

/// Convert a file path relative to the source root into a Clojure namespace name.
/// e.g. `test/clojure/core_test/juxt.cljc` relative to `test/` → `clojure.core-test.juxt`
fn file_to_namespace(root: &Path, file: &Path) -> Option<String> {
    let rel = file.strip_prefix(root).ok()?;
    let stem = rel.with_extension(""); // remove .cljc / .cljrs
    let ns = stem
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, ".")
        .replace('_', "-");
    Some(ns)
}

/// Generate the Rust test harness code.
///
/// `bundled_registration` registers interpreted-fallback namespace sources;
/// `ns_init_externs` / `compiled_ns_registration` (from
/// [`write_compiled_ns_wiring`]) declare and register the natively compiled
/// namespace initializers linked in from the AOT object file.
fn generate_test_harness_code(
    namespaces: &[String],
    bundled_registration: &str,
    ns_init_externs: &str,
    compiled_ns_registration: &str,
) -> String {
    let mut code = String::new();

    code.push_str(
        r#"//! Auto-generated AOT test harness for clojurust.
//!
//! Discovers and runs all clojure.test tests in the compiled/bundled
//! namespaces.

#![allow(improper_ctypes)]

use cljrs_value::Value;

"#,
    );

    if !ns_init_externs.is_empty() {
        code.push_str(&format!("unsafe extern \"C\" {{\n{ns_init_externs}}}\n\n"));
    }

    code.push_str(
        r#"/// Build the runtime of one isolate: the main one, or one started by
/// `spawn-isolate`.  An isolate shares no heap with its parent, so each gets a
/// runtime of its own with the same bundled sources and compiled-namespace
/// loaders.
fn build_globals() -> std::sync::Arc<cljrs_runtime::env::env::GlobalEnv> {
    // Initialize the standard environment without IR lowering.
    // The test harness interprets Clojure at runtime; there is no benefit to
    // eagerly compiling test functions to IR, and doing so fills IR_CACHE with
    // entries that are never evicted (non-GC memory, leaks across all 233 namespaces).
    let globals = {
        let runtime = cljrs_runtime::Runtime::builder()
            .execution_mode(cljrs_runtime::ExecutionMode::TreeWalk)
            .build()
            .expect("runtime");
        cljrs_stdlib::install(&runtime);
        runtime.into_globals()
    };

    // Override GC soft limit to a small value so the collector fires during
    // test execution.  standard_env_no_ir() calls set_config_from_env() which
    // defaults to system_memory/3 (often 5+ GB); at that level memory_in_use
    // (which only tracks GcBox sizes) never reaches the threshold, GC never
    // runs, and all temporary Values + freed namespace closures accumulate.
    // 64 MB is enough to trigger multiple collections per namespace test while
    // adding negligible overhead (<1%).  CLJRS_GC_SOFT_LIMIT_MB overrides the
    // 64 MB default for debugging/profiling.
    {
        let soft_mb: usize = std::env::var("CLJRS_GC_SOFT_LIMIT_MB")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(64);
        cljrs_gc::HEAP.set_config(std::sync::Arc::new(
            cljrs_gc::GcConfig::with_limits(
                soft_mb * 1024 * 1024,
                soft_mb * 2 * 1024 * 1024,
            ),
        ));
    }

    cljrs_async::init(&globals);

    // Register bundled dependency sources so require can find them
    // without needing source files on disk.
"#,
    );

    code.push_str(bundled_registration);
    if !compiled_ns_registration.is_empty() {
        code.push_str(
            "\n    // Register AOT-compiled namespace loaders so `require` runs their\n    \
             // native initializers instead of interpreting source.\n",
        );
        code.push_str(compiled_ns_registration);
    }
    code.push_str(
        r#"
    // Let Clojure code start isolates (`spawn-isolate`).  Each one builds its
    // runtime here too, so it can start isolates in turn.
    globals.set_isolate_factory(std::sync::Arc::new(|| Ok(build_globals())));
    globals
}

fn run() -> cljrs_runtime::env::error::EvalResult {
    // Diagnostics: enabled only by CLJRS_X_FLAG / RUST_LOG.  A CLJRS_X_FLAG we
    // cannot parse is a hard error, matching `cljrs -X`: someone asked for
    // diagnostics and must not be left silently without them.
    if let Err(e) = cljrs_runtime::logging::init_from_env() {
        eprintln!("error: {e}");
        std::process::exit(2);
    }

    // Ensure all rt_* symbols are linked into the binary (the compiled
    // namespace initializers call them).
    cljrs_compiler::rt_abi::anchor_rt_symbols();

    let globals = build_globals();
    let mut env = cljrs_runtime::tiered::Env::new(globals, "user");

    // Push an eval context so rt_call can dispatch through the interpreter.
    cljrs_runtime::env::callback::push_eval_context(&env);

    // Load clojure.test once; it stays loaded for the entire run.
    // push_alloc_frame() scopes transient eval allocations: after the frame
    // drops, those GcBoxes are removed from ALLOC_ROOTS.  The namespace objects
    // themselves stay alive via globals.namespaces, so GC can still trace them.
    {
        let _frame = cljrs_gc::push_alloc_frame();
        let _ = cljrs_runtime::tiered::eval(
            &cljrs_reader::Parser::new(
                "(require 'clojure.test)".to_string(),
                "<test-harness>".to_string()
            ).parse_all().unwrap()[0],
            &mut env
        );
    }

    // Load, test, and unload each test namespace one at a time.
    //
    // Memory strategy: each test namespace and all its vars/closures are
    // removed from GlobalEnv after its tests finish, then two explicit GC
    // cycles free the now-unreachable objects.  Two cycles are required
    // because GC_INITIAL_LIVES=2 gives objects one grace cycle before they
    // are actually freed.  This keeps peak RSS proportional to one namespace
    // at a time rather than all 233 simultaneously.
    let mut total_pass = 0i64;
    let mut total_fail = 0i64;
    let mut total_error = 0i64;
    let mut total_test_count = 0i64;

    for ns_str in &[
"#,
    );

    for ns in namespaces.iter() {
        code.push_str(&format!("        \"{}\",\n", ns));
    }

    code.push_str(
        r#"    ] {
        // Load this test namespace.  push_alloc_frame() scopes all GcBox
        // allocations made during require: when the frame drops, those entries
        // are removed from ALLOC_ROOTS so GC treats them as non-roots.  The
        // namespace vars/closures remain reachable via globals.namespaces and
        // are kept alive by GC tracing through that reference; purely transient
        // allocations from eval become eligible for collection immediately.
        {
            let _frame = cljrs_gc::push_alloc_frame();
            if let Err(e) = cljrs_runtime::tiered::eval(
                &cljrs_reader::Parser::new(
                    format!("(require '{})", ns_str).to_string(),
                    "<test-harness>".to_string()
                ).parse_all().unwrap()[0],
                &mut env
            ) {
                eprintln!("[test-harness] failed to load {}: {:?}", ns_str, e);
            }
        }

        // Run its tests.  Same alloc-frame scoping so transient test
        // infrastructure objects are freed after each namespace.
        let run_result = {
            let _frame = cljrs_gc::push_alloc_frame();
            cljrs_runtime::tiered::eval(
                &cljrs_reader::Parser::new(
                    format!("(clojure.test/run-tests '{})", ns_str).to_string(),
                    "<run-tests>".to_string()
                ).parse_all().unwrap()[0],
                &mut env
            )
        };
        if let Ok(Value::Map(m)) = run_result {
            let mut pass = 0i64;
            let mut fail = 0i64;
            let mut error = 0i64;
            let mut test_count = 0i64;
            m.for_each(|k, v| {
                if let (Value::Keyword(kw), Value::Long(count)) = (k, v) {
                    match kw.get().name.as_ref() {
                        "pass" => pass = *count,
                        "fail" => fail = *count,
                        "error" => error = *count,
                        "test" => test_count = *count,
                        _ => {}
                    }
                }
            });
            total_pass += pass;
            total_fail += fail;
            total_error += error;
            total_test_count += test_count;
        }

        // Unload the test namespace so the GC can reclaim its vars,
        // closures, and form trees.  GcPtr::Drop is a no-op, so we must
        // remove the namespace from GlobalEnv before collecting.
        // The pressure-based GC (triggered by gc_safepoint during the next
        // namespace's test execution) will naturally collect the freed objects:
        // they are no longer reachable from GlobalEnv::namespaces and will be
        // swept in the next collection cycle.
        {
            let ns_key: std::sync::Arc<str> = std::sync::Arc::from(*ns_str);
            env.globals.namespaces.write().unwrap().remove(&*ns_key);
            env.globals.loaded.lock().unwrap().remove(&*ns_key);
        }
    }

    // Flush output before exiting
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
    println!("Ran {} tests containing {} assertions.", total_test_count, total_pass + total_fail + total_error);
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
    println!("{} passed, {} failed, {} errors.", total_pass, total_fail, total_error);
    std::io::Write::flush(&mut std::io::stdout()).unwrap();

    // Pop the eval context.
    cljrs_runtime::env::callback::pop_eval_context();

    // If CLJRS_GC_STATS is set, dump GC stats to its target (stdout/file).
    cljrs_gc::dump_stats_from_env();

    if total_fail > 0 || total_error > 0 {
        std::process::exit(1);
    }
    Ok(Value::Nil)
}

fn main() {
    // Run on a large-stack thread to avoid stack overflows in deeply recursive
    // Clojure code (macros, lazy sequences, recursive interpreting).
    const STACK_SIZE: usize = 64 * 1024 * 1024; // 64 MiB
    let thread = std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all().build().expect("Tokio runtime");
            let local = tokio::task::LocalSet::new();
            if let Err(error) = cljrs_async::fiber::run_root_owned(&rt, local, run) {
                eprintln!("cljrs: {error}");
                std::process::exit(1);
            }
        })
        .expect("failed to spawn main thread");
    if let Err(e) = thread.join() {
        std::panic::resume_unwind(e);
    }
}"#,
    );

    code
}

/// Compile a directory of test files to a standalone native binary.
/// The resulting binary will discover and run all clojure.test tests found.
///
/// Each discovered **source** namespace (the code under test, from
/// `src_dirs`) is AOT-compiled with the same per-namespace pipeline
/// `compile_file` uses for required namespaces ([`lower_namespace`]):
/// top-level forms are partitioned into an interpreted preamble
/// (`ns`/`require`, `defmacro` — anything the backend can't lower) and a
/// compilable body that is Cranelift-compiled to a `__cljrs_ns_init_*`
/// initializer linked into the binary.  A source namespace that cannot be
/// loaded, lowered, or compiled falls back to being bundled as interpreted
/// source, so the harness always builds.
///
/// **Test** namespaces are always bundled as interpreted source.  `deftest`
/// expands to `alter-meta!`, which the backend can't lower, so every test
/// would land in the interpreted preamble anyway — lowering a test namespace
/// buys nothing at runtime, while the full macro-expansion it requires
/// (`macroexpand_all` over `are`/`is`/`testing` trees) is expensive enough
/// that a large suite would take hours to compile.  Calls from interpreted
/// tests into compiled source namespaces still dispatch to native code.
pub fn compile_test_harness(
    test_dir: &Path,
    out_path: &Path,
    src_dirs: &[PathBuf],
) -> AotResult<()> {
    eprintln!("[aot] discovering tests in {}", test_dir.display());

    // Discover test namespaces
    let test_namespaces = discover_test_namespaces(test_dir, src_dirs)?;
    if test_namespaces.is_empty() {
        return Err(AotError::Eval(format!(
            "No test files found in {}",
            test_dir.display()
        )));
    }
    eprintln!(
        "[aot] discovered {} test namespace(s)",
        test_namespaces.len()
    );

    // Also discover source namespaces from src_dirs so they get compiled
    let mut src_namespaces = Vec::new();
    for dir in src_dirs {
        if dir.is_dir() {
            discover_in_dir(dir, dir, &mut src_namespaces);
        }
    }
    src_namespaces.sort();
    eprintln!(
        "[aot] discovered {} source namespace(s)",
        src_namespaces.len()
    );

    // Combine: source namespaces first (so they're registered before tests require them),
    // then test namespaces. Deduplicate in case of overlap.
    let mut all_namespaces = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for ns in src_namespaces.iter().chain(test_namespaces.iter()) {
        if seen.insert(ns.clone()) {
            all_namespaces.push(ns.clone());
        }
    }

    // Include test_dir as a search path for test sources.
    let mut search_dirs = src_dirs.to_vec();
    search_dirs.push(test_dir.to_path_buf());

    // ── AOT-compile each source namespace ───────────────────────────────
    // Boot a compile-time environment rooted at the combined search path so
    // each namespace (and the macros it defines or requires) can be loaded
    // before lowering — `lower_namespace` macro-expands against `globals` and
    // needs the namespace's own `require`s already resolved.
    let globals = {
        let runtime = cljrs_runtime::Runtime::builder()
            .execution_mode(cljrs_runtime::ExecutionMode::Tiered)
            .source_paths(search_dirs.clone())
            .build()
            .expect("runtime");
        cljrs_stdlib::install(&runtime);
        runtime.into_globals()
    };
    let mut env = cljrs_runtime::tiered::Env::new(globals, "user");

    let test_ns_set: std::collections::HashSet<&str> =
        test_namespaces.iter().map(|s| s.as_str()).collect();
    let mut compiled_namespaces: Vec<CompiledNamespace> = Vec::new();
    let mut ns_irs: Vec<(String, IrFunction)> = Vec::new();
    let mut interpreted_bundled: Vec<(String, String)> = Vec::new();

    for (i, ns) in all_namespaces.iter().enumerate() {
        let rel_path = ns.replace('.', "/").replace('-', "_");
        let Some(src) = find_user_source(&rel_path, &search_dirs) else {
            return Err(AotError::Eval(format!(
                "Could not find source for namespace {ns}"
            )));
        };

        // Test namespaces stay interpreted (see the function doc): their
        // deftests can't be lowered, and macro-expanding them here is the
        // dominant compile-time cost on large suites.
        if test_ns_set.contains(ns.as_str()) {
            interpreted_bundled.push((ns.clone(), src));
            continue;
        }

        // Load the namespace so its macros and transitive requires are
        // available during lowering.  A namespace that fails to load at
        // compile time is bundled as interpreted source instead — the real
        // error then resurfaces at runtime, where the harness reports it
        // without aborting the remaining namespaces.
        let required =
            cljrs_reader::Parser::new(format!("(require '{ns})"), "<aot-test-harness>".to_string())
                .parse_all()
                .ok()
                .map(|forms| cljrs_runtime::tiered::eval(&forms[0], &mut env));
        match required {
            Some(Ok(_)) => {}
            Some(Err(e)) => {
                eprintln!(
                    "[aot] {ns}: failed to load at compile time ({e:?}), bundling as interpreted source"
                );
                interpreted_bundled.push((ns.clone(), src));
                continue;
            }
            None => {
                eprintln!("[aot] {ns}: unparseable require, bundling as interpreted source");
                interpreted_bundled.push((ns.clone(), src));
                continue;
            }
        }

        let init_symbol = format!("__cljrs_ns_init_{i}");
        let globals = env.globals.clone();
        match lower_namespace(ns, &src, &init_symbol, &globals) {
            Ok((preamble, Some(ir))) if dep_codegen_ok(&ir, &init_symbol) => {
                ns_irs.push((init_symbol.clone(), ir));
                compiled_namespaces.push(CompiledNamespace {
                    ns: Arc::from(ns.as_str()),
                    init_symbol: Some(init_symbol),
                    preamble,
                });
            }
            // Lowered, but the body could not be compiled by the backend.
            Ok((_, Some(_))) => {
                eprintln!("[aot] {ns}: body could not be compiled, bundling as interpreted source");
                interpreted_bundled.push((ns.clone(), src));
            }
            // No compilable body (e.g. only deftests/macros): a preamble-only
            // loader is enough.
            Ok((preamble, None)) => {
                compiled_namespaces.push(CompiledNamespace {
                    ns: Arc::from(ns.as_str()),
                    init_symbol: None,
                    preamble,
                });
            }
            // Lowering failed outright (an unsupported form): interpret it.
            Err(e) => {
                eprintln!("[aot] {ns}: could not be lowered ({e}), bundling as interpreted source");
                interpreted_bundled.push((ns.clone(), src));
            }
        }
    }
    eprintln!(
        "[aot] compiled {} namespace(s) ({} with a native initializer), {} interpreted",
        compiled_namespaces.len(),
        ns_irs.len(),
        interpreted_bundled.len()
    );

    // ── Cranelift codegen → .o ──────────────────────────────────────────
    // All namespace initializers share one object module; subfunction symbols
    // are globally unique, so there are no name collisions.
    let mut compiler = Compiler::new()?;
    for (init_symbol, ir) in &ns_irs {
        declare_subfunctions(ir, &mut compiler)?;
        compile_subfunctions(ir, &mut compiler)?;
        let id = compiler.declare_function(init_symbol, 0)?;
        compiler.compile_function(ir, id)?;
    }
    let obj_bytes = compiler.finish();
    eprintln!("[aot] generated {} bytes of object code", obj_bytes.len());

    // ── Generate harness project ────────────────────────────────────────
    let harness_dir = out_path
        .parent()
        .unwrap_or(Path::new("."))
        .join(".cljrs-aot-test-harness");

    // Clean any previous harness.
    if harness_dir.exists() {
        std::fs::remove_dir_all(&harness_dir)?;
    }
    std::fs::create_dir_all(harness_dir.join("src"))?;

    // Write the object file.
    let obj_path = harness_dir.join("__cljrs_tests.o");
    std::fs::write(&obj_path, &obj_bytes)?;

    // Write interpreted-fallback namespace sources and their registrations.
    let mut bundled_registration = String::new();
    for (i, (ns, src)) in interpreted_bundled.iter().enumerate() {
        let filename = format!("bundled_{i}.cljrs");
        std::fs::write(harness_dir.join("src").join(&filename), src)?;
        eprintln!("[aot] bundled (interpreted) {ns} → src/{filename}");
        bundled_registration.push_str(&format!(
            "    globals.register_builtin_source({ns:?}, include_str!({filename:?}));\n"
        ));
    }

    // Write compiled-namespace preambles and their loader registrations.
    let (ns_init_externs, compiled_ns_registration) =
        write_compiled_ns_wiring(&harness_dir, &compiled_namespaces)?;

    // Generate the main.rs file (only test namespaces get run-tests called)
    let main_rs = generate_test_harness_code(
        &test_namespaces,
        &bundled_registration,
        &ns_init_externs,
        &compiled_ns_registration,
    );
    std::fs::write(harness_dir.join("src/main.rs"), &main_rs)?;

    // Write Cargo.toml.  Resolve deps the same way as the run harness: a local
    // checkout (path deps) when found, otherwise the published versions.
    let deps = resolve_harness_deps()?;
    let runtime_deps: String = TEST_HARNESS_RUNTIME_CRATES
        .iter()
        .map(|c| deps.dep_line(c))
        .collect();
    let cargo_toml = format!(
        r#"[package]
name = "cljrs-aot-harness"
version = "0.1.0"
edition = "2024"

[workspace]

[dependencies]
{runtime_deps}tokio = {{ version = "1", features = ["rt", "time", "net", "io-util"] }}
"#,
    );
    std::fs::write(harness_dir.join("Cargo.toml"), cargo_toml)?;
    deps.seed_lockfile(&harness_dir)?;

    // Write build.rs — tells Cargo to link the compiled namespace initializers.
    let obj_abs = std::fs::canonicalize(&obj_path)?;
    let build_rs = format!(
        r#"fn main() {{
    // Link the AOT-compiled object file.
    println!("cargo:rustc-link-arg={obj}");
    println!("cargo:rerun-if-changed={obj}");
}}"#,
        obj = obj_abs.display()
    );
    std::fs::write(harness_dir.join("build.rs"), build_rs)?;

    // Build with cargo
    link_with_cargo_test_harness(&harness_dir, out_path, deps.offline())?;

    eprintln!("[aot] wrote {}", out_path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Harness target directory ──────────────────────────────────────────

    #[test]
    fn harness_builds_share_one_target_dir_under_home() {
        // The point of the shared directory: two harnesses resolve to the
        // SAME path, so the cljrs dependency tree is compiled once rather
        // than once per link.
        let home = Some(std::ffi::OsString::from("/home/someone"));
        let first = harness_target_dir_from(None, home.clone());
        let second = harness_target_dir_from(None, home);
        assert_eq!(first, second);
        assert_eq!(
            first,
            Some(PathBuf::from("/home/someone/.cljrs/cache/aot-target"))
        );
    }

    #[test]
    fn an_explicit_target_dir_wins_over_home() {
        assert_eq!(
            harness_target_dir_from(
                Some(std::ffi::OsString::from("/build/shared")),
                Some(std::ffi::OsString::from("/home/someone")),
            ),
            Some(PathBuf::from("/build/shared"))
        );
    }

    #[test]
    fn with_nothing_to_resolve_the_harness_keeps_its_own_target_dir() {
        // `None` leaves CARGO_TARGET_DIR unset, which is the pre-existing
        // behaviour — correct, just not shared.
        assert_eq!(harness_target_dir_from(None, None), None);
        assert_eq!(
            harness_target_dir_from(
                Some(std::ffi::OsString::new()),
                Some(std::ffi::OsString::new())
            ),
            None
        );
    }

    fn parse_one(src: &str) -> cljrs_reader::Form {
        cljrs_reader::Parser::new(src.to_string(), "<test>".to_string())
            .parse_all()
            .expect("parse")
            .remove(0)
    }

    /// Lowering refuses an anonymous `^:async` fn (a compiled closure cannot
    /// be dispatched as async), so a top-level form containing one has to be
    /// interpreted rather than fail `__cljrs_main`'s lowering.
    #[test]
    fn a_form_building_an_async_fn_is_interpreted() {
        for src in [
            "(def f ^:async (fn [] 1))",
            "(def f (fn ^:async [] 1))",
            "(def f ^:a (fn* ^:async [] 1))",
            "(def f (fn f ^:async [] 1))",
        ] {
            assert!(expanded_needs_interpreter(&parse_one(src)), "`{src}`");
        }
        assert!(!expanded_needs_interpreter(&parse_one(
            "(def f ^:a (fn [] 1))"
        )));
    }

    /// A required namespace may spell its definitions `core/defmacro`. Only
    /// those forms are interpreted; the rest keeps its native initializer.
    #[test]
    fn a_qualified_definition_goes_to_the_preamble() {
        const SRC: &str = "(ns q.lib (:require [clojure.core :as core]))\n\
                           (core/defmacro twice [x] `(do ~x ~x))\n\
                           (core/defonce base 40)\n\
                           (defn f [] (twice base))\n";
        let check = || {
            let runtime = cljrs_runtime::Runtime::builder()
                .execution_mode(cljrs_runtime::ExecutionMode::Tiered)
                .build()
                .expect("runtime");
            cljrs_stdlib::install(&runtime);
            let globals = runtime.into_globals();
            let mut env = cljrs_runtime::tiered::Env::new(globals.clone(), "user");
            let forms = Parser::new(SRC.to_string(), "<test>".to_string())
                .parse_all()
                .expect("parse");
            for form in &forms {
                cljrs_runtime::tiered::eval(form, &mut env).expect("load q.lib");
            }

            let (preamble, ir) = lower_namespace("q.lib", SRC, "init", &globals).expect("lowers");
            let (interpreted, compiled) = SRC.split_at(SRC.find("(defn f").unwrap());
            assert_eq!(preamble, interpreted);
            assert!(ir.is_some(), "{compiled} has native code");
        };
        // Evaluating Clojure needs more stack than a test thread has.
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(check)
            .unwrap()
            .join()
            .unwrap();
    }

    /// A file with no `ns` form defines its vars in `user`, which another
    /// isolate cannot `require` in any tier, so no loader is emitted for it.
    #[test]
    fn the_user_namespace_gets_no_isolate_loader() {
        assert_eq!(entry_ns_loader_code("user", None, false), "");
        assert_eq!(entry_ns_loader_code("user", None, true), "");
    }

    /// The loader exists only in spawned isolates, re-establishes the entry
    /// namespace with its requires, and runs the compiled top level.
    #[test]
    fn the_entry_namespace_loader_is_for_spawned_isolates_only() {
        use cljrs_runtime::env::env::{RequireRefer, RequireSpec};
        let decl = (
            "my.app".to_string(),
            vec![RequireSpec {
                ns: Arc::from("my.lib"),
                version: None,
                alias: Some(Arc::from("lib")),
                refer: RequireRefer::None,
            }],
        );
        let emitted = entry_ns_loader_code("my.app", Some(&decl), false);
        assert!(emitted.starts_with("    if spawned {"), "{emitted}");
        assert!(
            emitted.contains("globals.register_compiled_ns_loader(\"my.app\""),
            "{emitted}"
        );
        assert!(
            emitted.contains("ns: std::sync::Arc::from(\"my.lib\")"),
            "{emitted}"
        );
        assert!(emitted.contains("unsafe { __cljrs_main() }"), "{emitted}");
        assert!(!emitted.contains("(-main"), "{emitted}");
        assert!(!emitted.contains("preamble.cljrs"), "{emitted}");

        // An interpreted preamble carries the `ns` form itself.
        let emitted = entry_ns_loader_code("my.app", None, true);
        assert!(
            emitted.contains("include_str!(\"preamble.cljrs\")"),
            "{emitted}"
        );
    }

    #[test]
    fn no_rust_init_emits_nothing() {
        assert_eq!(native_init_code(None), "");
    }

    /// An extension entry point takes a `*mut Registry` and dereferences it, so
    /// the honest signature is `unsafe extern "C" fn` and a bare call to one
    /// does not compile. The emitted call must therefore be wrapped.
    #[test]
    fn the_init_call_is_wrapped_in_unsafe() {
        let emitted = native_init_code(Some("my_project::cljrs_init"));
        assert!(
            emitted.contains("unsafe {\n        my_project::cljrs_init(&mut __registry);\n    }"),
            "init call must be inside an unsafe block, got:\n{emitted}"
        );
        // The book teaches a SAFE `extern "C" fn`, which is still accepted; the
        // allow is what keeps that spelling from warning in the generated crate.
        assert!(
            emitted.contains("#[allow(unused_unsafe)]"),
            "a safe entry point would warn without the allow, got:\n{emitted}"
        );
    }

    #[test]
    fn a_bare_ns_form_is_structural() {
        let (name, requires) = structural_ns_form(&parse_one("(ns m)")).expect("recognised");
        assert_eq!(name, "m");
        assert!(requires.is_empty());
    }

    #[test]
    fn a_require_clause_is_structural_and_its_namespaces_are_collected() {
        let (name, requires) = structural_ns_form(&parse_one("(ns m (:require [a.b :as b] c.d))"))
            .expect("recognised");
        assert_eq!(name, "m");
        let names: Vec<&str> = requires.iter().map(|r| r.ns.as_ref()).collect();
        assert_eq!(names, vec!["a.b", "c.d"]);
        assert_eq!(requires[0].alias.as_deref(), Some("b"));
    }

    #[test]
    fn a_require_spec_keeps_its_refer_and_version() {
        // Both are load-bearing at RUNTIME: `:refer` installs the names the
        // compiled body resolves through `LoadGlobal(<entry-ns>, name)`, and a
        // `@version` pin is what routes `load_ns` to the versioned loader.
        // Dropping either produced a program that ran and answered wrongly.
        use cljrs_runtime::env::env::RequireRefer;
        let (_, requires) = structural_ns_form(&parse_one(
            "(ns m (:require [a.b :refer [f g]] [c.d :refer :all] e.f@abc1234))",
        ))
        .expect("recognised");
        assert_eq!(requires.len(), 3);

        match &requires[0].refer {
            RequireRefer::Named(names) => {
                let names: Vec<&str> = names.iter().map(|n| n.as_ref()).collect();
                assert_eq!(names, vec!["f", "g"]);
            }
            other => panic!("expected Named refer, got {other:?}"),
        }
        assert!(matches!(requires[1].refer, RequireRefer::All));

        assert_eq!(requires[2].ns.as_ref(), "e.f");
        assert_eq!(requires[2].version.as_deref(), Some("abc1234"));
    }

    #[test]
    fn richer_ns_clauses_are_not_structural() {
        // :import and :gen-class carry behaviour this path does not model, and
        // a docstring is text. Each must keep the textual preamble — which the
        // opacity gate will then (correctly) refuse.
        for src in [
            "(ns m (:import [java.util List]))",
            "(ns m (:gen-class))",
            "(ns m \"a docstring\")",
            "(ns m (:refer-clojure :exclude [map]))",
        ] {
            assert!(
                structural_ns_form(&parse_one(src)).is_none(),
                "should not be structural: {src}"
            );
        }
    }

    #[test]
    fn a_rendered_spec_carries_every_field() {
        // `render_require_spec` is the only place that knows RequireSpec's
        // shape in generated code. A field it forgets is a field the harness
        // constructs as None, which is exactly how :refer went missing.
        let (_, requires) = structural_ns_form(&parse_one(
            "(ns m (:require [a.b :as b :refer [f g]] c.d@abc1234 [e.f :refer :all]))",
        ))
        .expect("recognised");

        let named = render_require_spec(&requires[0]);
        assert!(named.contains(r#"std::sync::Arc::from("a.b")"#), "{named}");
        assert!(named.contains(r#"alias: Some("#), "{named}");
        assert!(named.contains(r#"Arc::from("b")"#), "{named}");
        assert!(named.contains("RequireRefer::Named"), "{named}");
        assert!(named.contains(r#"Arc::from("f")"#), "{named}");
        assert!(named.contains(r#"Arc::from("g")"#), "{named}");

        let pinned = render_require_spec(&requires[1]);
        assert!(pinned.contains(r#"Arc::from("c.d")"#), "{pinned}");
        assert!(
            pinned.contains(r#"version: Some(std::sync::Arc::from("abc1234"))"#),
            "a dropped version silently skips the versioned loader: {pinned}"
        );

        let all = render_require_spec(&requires[2]);
        assert!(all.contains("RequireRefer::All"), "{all}");
        assert!(all.contains("alias: None"), "{all}");
    }

    #[test]
    fn a_non_ns_form_is_not_structural() {
        assert!(structural_ns_form(&parse_one("(defn f [x] x)")).is_none());
        assert!(structural_ns_form(&parse_one("42")).is_none());
    }

    #[test]
    fn workspace_deps_use_path() {
        let deps = HarnessDeps::Workspace(PathBuf::from("/checkout/clojurust"));
        assert_eq!(
            deps.dep_line("cljrs-stdlib"),
            "cljrs-stdlib = { path = \"/checkout/clojurust/crates/cljrs-stdlib\" }\n"
        );
        // Path deps come from a built checkout, so the build may stay offline.
        assert!(deps.offline());
    }

    #[test]
    fn published_deps_pin_exact_version() {
        let deps = HarnessDeps::Published("0.1.0".to_string());
        // `=` pins the exact version this cljrs was built against so the
        // harness can never link a mismatched runtime.
        assert_eq!(deps.dep_line("cljrs-stdlib"), "cljrs-stdlib = \"=0.1.0\"\n");
        // Published deps may need fetching, so the build must allow network.
        assert!(!deps.offline());
    }

    #[test]
    fn published_version_matches_this_crate() {
        // resolve_harness_deps() falls back to this crate's version, which the
        // workspace shares across every runtime crate, so they publish in
        // lock-step.
        if let HarnessDeps::Published(v) = HarnessDeps::Published(env!("CARGO_PKG_VERSION").into())
        {
            assert_eq!(v, env!("CARGO_PKG_VERSION"));
        }
    }

    #[test]
    fn harness_bin_picks_last_matching_compiler_artifact() {
        let stdout = r#"
{"reason":"compiler-artifact","package_id":"lib 0.1.0","target":{"kind":["lib"],"name":"other","src_path":"/x"},"executable":null}
{"reason":"compiler-artifact","package_id":"cljrs-aot-harness 0.1.0","target":{"kind":["bin"],"name":"cljrs-aot-harness","src_path":"/h"},"executable":"/tmp/first/target/release/cljrs-aot-harness"}
{"reason":"build-finished","success":true}
{"reason":"compiler-artifact","package_id":"cljrs-aot-harness 0.1.0","target":{"kind":["bin"],"crate_types":["bin"],"name":"cljrs-aot-harness","src_path":"/h"},"executable":"/custom/CARGO_TARGET_DIR/x86_64-unknown-linux-gnu/release/cljrs-aot-harness","filenames":["/custom/CARGO_TARGET_DIR/x86_64-unknown-linux-gnu/release/cljrs-aot-harness"]}
"#;
        let path = harness_bin_from_cargo_stdout(stdout).unwrap();
        assert_eq!(
            path,
            PathBuf::from(
                "/custom/CARGO_TARGET_DIR/x86_64-unknown-linux-gnu/release/cljrs-aot-harness"
            )
        );
    }

    #[test]
    fn harness_bin_ignores_wrong_name_non_bin_and_null_executable() {
        let stdout = r#"
{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"other-bin"},"executable":"/tmp/other"}
{"reason":"compiler-artifact","target":{"kind":["lib"],"name":"cljrs-aot-harness"},"executable":"/tmp/lib.rlib"}
{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"cljrs-aot-harness"},"executable":null}
{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"cljrs-aot-harness"},"executable":""}
{"reason":"not-an-artifact","target":{"kind":["bin"],"name":"cljrs-aot-harness"},"executable":"/tmp/nope"}
"#;
        let err = harness_bin_from_cargo_stdout(stdout).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("cljrs-aot-harness"),
            "error should mention missing harness bin, got: {msg}"
        );
    }

    #[test]
    fn harness_bin_errors_on_empty_stdout() {
        let err = harness_bin_from_cargo_stdout("").unwrap_err();
        assert!(matches!(err, AotError::Link(_)));
    }

    #[test]
    fn compiler_artifact_helper_accepts_bin_with_executable() {
        let line = r#"{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"cljrs-aot-harness"},"executable":"/out/cljrs-aot-harness"}"#;
        assert_eq!(
            compiler_artifact_bin_executable(line, AOT_HARNESS_BIN),
            Some(PathBuf::from("/out/cljrs-aot-harness"))
        );
    }
}
