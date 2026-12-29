//! Namespace file loader: resolves `require` to source files and evaluates them.

#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::sync::Arc;

use crate::env::env::{Env, GlobalEnv, RequireRefer, RequireSpec};
use crate::env::error::{EvalError, EvalResult};
use cljrs_value::types::Realizer;

/// Find, load, and wire up the source file for `spec.ns`.
///
/// - Idempotent: if already loaded, skips file evaluation but still applies
///   alias/refer in the *current* namespace.
/// - Cycle detection: returns an error if the current computation (same
///   thread *and* fiber) is already loading `spec.ns` (true circular require).
/// - Concurrent coordination: if a *different* thread or fiber is loading
///   `spec.ns`, waits for it to finish (via `GlobalEnv::loading_done`, which
///   parks a fiber and blocks a plain thread) instead of reporting a spurious
///   "circular require" error.
/// - Versioned require: if `spec.version` is set, delegates to
///   `load_versioned_ns` which fetches source at the given commit.
pub fn load_ns(globals: Arc<GlobalEnv>, spec: &RequireSpec, current_ns: &str) -> EvalResult<()> {
    load_ns_with(globals, spec, current_ns, false)
}

/// [`load_ns`] for `(require spec :reload)`: evaluates the source again when
/// the namespace is already loaded.  If that fails, the namespace stays loaded
/// with what the source defined up to the error.
///
/// A versioned namespace is immutable and is not evaluated again.
pub fn reload_ns(globals: Arc<GlobalEnv>, spec: &RequireSpec, current_ns: &str) -> EvalResult<()> {
    load_ns_with(globals, spec, current_ns, true)
}

fn load_ns_with(
    globals: Arc<GlobalEnv>,
    spec: &RequireSpec,
    current_ns: &str,
    reload: bool,
) -> EvalResult<()> {
    // Versioned require: delegate entirely to the versioned loader.
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(ref commit) = spec.version {
        return load_versioned_ns(globals, spec, commit, current_ns);
    }
    #[cfg(target_arch = "wasm32")]
    if spec.version.is_some() {
        return Err(EvalError::Runtime(
            "versioned require is not supported in WASM".to_string(),
        ));
    }

    let ns_name = &spec.ns;

    if (reload || !globals.is_loaded(ns_name))
        && let Some(claim) = claim_or_wait(&globals, ns_name, reload)?
    {
        let result = do_load(&globals, ns_name);
        claim.finish(result.is_ok());
        result?;
    }

    // Apply alias.
    if let Some(alias) = &spec.alias {
        globals.add_alias(current_ns, alias, ns_name);
    }

    // Apply refer.
    match &spec.refer {
        RequireRefer::None => {}
        RequireRefer::All => globals.refer_all(current_ns, ns_name),
        RequireRefer::Named(names) => globals.refer_named(current_ns, ns_name, names),
        RequireRefer::Use(filter) => globals
            .refer_use(current_ns, ns_name, filter)
            .map_err(EvalError::Runtime)?,
    }

    Ok(())
}

/// An exclusive claim on loading one namespace, held by the computation that
/// must load it.  Dropping the claim — including on an unwind or a cancelled
/// fiber — releases it and wakes waiters, which then retry the load.
pub(crate) struct LoadClaim<'a> {
    globals: &'a GlobalEnv,
    ns_name: Arc<str>,
}

impl LoadClaim<'_> {
    /// Release the claim, marking the namespace loaded first when `loaded`.
    pub(crate) fn finish(self, loaded: bool) {
        if loaded {
            self.globals.mark_loaded(&self.ns_name);
        }
        // `Drop` releases the claim and notifies waiters.
    }
}

impl Drop for LoadClaim<'_> {
    fn drop(&mut self) {
        if let Ok(mut loading) = self.globals.loading.lock() {
            loading.remove(self.ns_name.as_ref());
        }
        self.globals.loading_done.notify_all();
    }
}

/// Claim `ns_name` for loading by the current computation, or wait until the
/// computation that claimed it finishes.
///
/// A computation is a thread plus, when running on one, a fiber
/// ([`Realizer`]): two fibers sharing an OS thread are distinct loaders.
///
/// Returns `Ok(Some(claim))` if the caller claimed the namespace and must
/// load it, then release the claim with [`LoadClaim::finish`].
/// Returns `Ok(None)` if another computation loaded it while we waited, unless
/// `reload` asks for a load of our own.
/// Returns `Err` on a genuine circular require (same computation), or when
/// waiting would block the isolate thread on one of its own parked fibers.
pub(crate) fn claim_or_wait<'a>(
    globals: &'a GlobalEnv,
    ns_name: &Arc<str>,
    reload: bool,
) -> EvalResult<Option<LoadClaim<'a>>> {
    let me = Realizer::current();
    loop {
        // Register before checking so a release between the check and the
        // wait is not missed.
        let listener = globals.loading_done.listen();
        let mut loading = globals.loading.lock().unwrap();
        match loading.get(ns_name.as_ref()) {
            None => {
                // The previous owner may have finished between our
                // `is_loaded` check and taking the lock.
                if !reload && globals.is_loaded(ns_name) {
                    return Ok(None);
                }
                loading.insert(ns_name.clone(), me);
                return Ok(Some(LoadClaim {
                    globals,
                    ns_name: ns_name.clone(),
                }));
            }
            Some(&owner) if owner == me => {
                return Err(EvalError::Runtime(format!("circular require: {ns_name}")));
            }
            Some(&owner) => {
                // Another thread or fiber is loading this namespace.  Wait
                // for it to finish; never hold `loading` across the wait.
                owner.ensure_can_wait().map_err(EvalError::Runtime)?;
                drop(loading);
                listener.wait(None);
                if !reload && globals.is_loaded(ns_name) {
                    return Ok(None);
                }
                // The load failed or was abandoned, or we want our own: loop
                // and try to claim.
            }
        }
    }
}

/// Run `load`, then give `*ns*` back the value it had, also when `load` fails:
/// the `(ns ...)` form of a loaded file must not move its caller.
pub(crate) fn keeping_current_ns<T>(globals: &GlobalEnv, load: impl FnOnce() -> T) -> T {
    let var = globals.lookup_var("clojure.core", "*ns*");
    let saved = var.as_ref().and_then(crate::env::dynamics::deref_var);
    let result = load();
    if let (Some(var), Some(saved)) = (var, saved) {
        crate::env::dynamics::set_var(&var, saved);
    }
    result
}

/// Evaluate the source file for `ns_name`, returning Ok(()) or an error.
/// The caller is responsible for claiming/releasing the namespace in the
/// `loading` map.
fn do_load(globals: &Arc<GlobalEnv>, ns_name: &Arc<str>) -> EvalResult<()> {
    // AOT-compiled namespace: a binary produced by `cljrs compile` registers a
    // loader for each required namespace.  Run it instead of interpreting
    // source — the loader evaluates a small interpreted preamble (ns/require,
    // macros) and then calls the namespace's natively compiled initializer.
    if let Some(loader) = globals.compiled_ns_loader(ns_name) {
        // Ensure the namespace exists before its compiled `def`s run, then
        // pre-refer clojure.core so the preamble can use core fns before its
        // own `(ns ...)` form (mirrors the source-file path below).
        globals.get_or_create_ns(ns_name);
        if ns_name.as_ref() != "clojure.core" {
            globals.refer_core(ns_name);
        }
        return keeping_current_ns(globals, || loader(globals));
    }

    // Resolve namespace name: check built-in registry first, then disk.
    // Clojure convention: dots → path separators, hyphens → underscores.
    let rel_path = ns_name.replace('.', "/").replace('-', "_");
    let src_paths = globals.source_paths.read().unwrap().clone();
    let (src, file_path): (String, String) = if let Some(builtin) = globals.builtin_source(ns_name)
    {
        (builtin.to_owned(), format!("<builtin:{ns_name}>"))
    } else if let Some(found) = find_source_file(&rel_path, &src_paths) {
        found
    } else {
        // No Clojure source on the path.  Before giving up, try loading the
        // namespace from a native dependency declared in `cljrs.edn` with
        // `:rust/load :dylib` (the hook is installed by the CLI).  A
        // pure-native package has no `.cljrs`/`.cljc` file, so this is the
        // only path that brings it in via a plain `require`.
        if try_native_require(globals, ns_name)? {
            return Ok(());
        }
        // A namespace registered from Rust has no source to evaluate again.
        let ns = globals.get_or_create_ns(ns_name);
        if globals.is_loaded(ns_name) && ns.get().source_file.lock().unwrap().is_none() {
            return Ok(());
        }
        return Err(EvalError::Runtime(format!(
            "Could not find namespace {ns_name} on source path"
        )));
    };

    // Record source location on the namespace for versioned resolution.
    // Only meaningful for real files (not builtins) and non-WASM targets.
    #[cfg(not(target_arch = "wasm32"))]
    if !file_path.starts_with("<builtin:") {
        let repo_root = globals
            .vcs()
            .and_then(|vcs| vcs.find_repo_root(Path::new(&file_path)))
            .map(|p| p.display().to_string());
        let ns_ptr = globals.get_or_create_ns(ns_name);
        ns_ptr
            .get()
            .set_source_location(&file_path, repo_root.as_deref());
    }

    // Pre-refer clojure.core so code in the file can use core fns before (ns ...).
    if ns_name.as_ref() != "clojure.core" {
        globals.refer_core(ns_name);
    }

    // Evaluate the file in a new Env rooted at the namespace being loaded.
    keeping_current_ns(globals, || {
        let mut env = Env::new(globals.clone(), ns_name);
        let mut parser = cljrs_reader::Parser::new(src, file_path);
        let forms = parser.parse_all().map_err(EvalError::Read)?;
        for form in forms {
            // Alloc frame per top-level form: all allocations during this
            // form's evaluation are rooted.  Frame pops between forms,
            // allowing GC to collect temporaries from previous forms.
            let _alloc_frame = cljrs_gc::push_alloc_frame();
            crate::interp::eval::eval_discard(&form, &mut env).map_err(|e| annotate(e, ns_name))?;
        }
        Ok(())
    })
}

/// Consult the native-dependency `require` loader (installed by the CLI)
/// for `ns_name`.  Returns `Ok(true)` when a `:rust/load :dylib` dep covering
/// the namespace was built and its exports registered into the unversioned
/// namespace; `Ok(false)` when no loader is installed or no dep covers the
/// namespace; `Err` when a covering dep failed to build or load.
fn try_native_require(globals: &Arc<GlobalEnv>, ns_name: &Arc<str>) -> EvalResult<bool> {
    let loader = globals.native_require_loader.read().unwrap().clone();
    match loader {
        Some(loader) => loader(globals, ns_name),
        None => Ok(false),
    }
}

// ── Versioned namespace loading ───────────────────────────────────────────────

/// Load `spec.ns` at `commit`, registering the result as the namespace
/// `"<spec.ns>@<commit>"` in the global namespace table.
///
/// Idempotent: if the versioned namespace is already loaded, only applies the
/// alias/refer from `spec` in `current_ns`.  The actual loading lives in
/// `crate::env::versioned::ensure_versioned_ns_loaded`, shared with the per-symbol
/// resolver used by all execution tiers.
#[cfg(not(target_arch = "wasm32"))]
pub fn load_versioned_ns(
    globals: Arc<GlobalEnv>,
    spec: &RequireSpec,
    commit: &str,
    current_ns: &str,
) -> EvalResult<()> {
    let versioned_ns_name =
        crate::env::versioned::ensure_versioned_ns_loaded(&globals, &spec.ns, commit)?;
    apply_alias_refer(&globals, &versioned_ns_name, current_ns, spec)
}

/// Apply the alias and refer clauses from `spec` into `current_ns`, using
/// `effective_ns` as the source namespace (which may be `"base@commit"`).
#[cfg(not(target_arch = "wasm32"))]
fn apply_alias_refer(
    globals: &GlobalEnv,
    effective_ns: &Arc<str>,
    current_ns: &str,
    spec: &RequireSpec,
) -> EvalResult<()> {
    if let Some(alias) = &spec.alias {
        globals.add_alias(current_ns, alias, effective_ns);
    }
    match &spec.refer {
        RequireRefer::None => {}
        RequireRefer::All => globals.refer_all(current_ns, effective_ns),
        RequireRefer::Named(names) => globals.refer_named(current_ns, effective_ns, names),
        RequireRefer::Use(filter) => globals
            .refer_use(current_ns, effective_ns, filter)
            .map_err(EvalError::Runtime)?,
    }
    Ok(())
}

pub(crate) fn find_source_file(
    rel: &str,
    src_paths: &[std::path::PathBuf],
) -> Option<(String, String)> {
    for dir in src_paths {
        for ext in &[".cljrs", ".cljc"] {
            let path = dir.join(format!("{rel}{ext}"));
            if path.exists() {
                let src = std::fs::read_to_string(&path).ok()?;
                return Some((src, path.display().to_string()));
            }
        }
    }
    None
}

/// Wrap an EvalError with namespace context.  Read errors (which carry
/// file/line/col in CljxError) are passed through unchanged so the CLI can
/// render them with full location information.
pub(crate) fn annotate(e: EvalError, ns_name: &Arc<str>) -> EvalError {
    match e {
        // Preserve read errors — they carry source location.
        EvalError::Read(_) => e,
        // Propagate recur unchanged (internal signal).
        EvalError::Recur(_) => e,
        // Annotate everything else with the namespace being loaded.
        other => EvalError::Runtime(format!("in {ns_name}: {other}")),
    }
}
