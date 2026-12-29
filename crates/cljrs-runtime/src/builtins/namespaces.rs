//! Namespace reflection: `find-ns`, `ns-publics`, `resolve`, `intern` and the
//! like.
//!
//! These are ordinary native functions. The namespace table and the current
//! namespace come from the eval context that every native call runs in, so a
//! direct call, a call through a function value, and every execution tier reach
//! the same code.

use std::collections::HashMap;
use std::sync::Arc;

use cljrs_gc::GcPtr;
use cljrs_value::{
    MapValue, Namespace, PersistentList, Symbol, Value, ValueError, ValueResult, Var,
};

use crate::env::env::GlobalEnv;

fn context() -> ValueResult<(Arc<GlobalEnv>, Arc<str>)> {
    crate::env::callback::capture_eval_context()
        .ok_or_else(|| ValueError::Other("no namespaces outside an eval context".into()))
}

/// The namespace `resolve` and `eval` work in: the value of `*ns*`, or
/// `fallback` when that is not a namespace.
///
/// They differ inside a macro: the running code belongs to the namespace that
/// defines the macro, and `*ns*` is the one that uses it.
pub(crate) fn current_ns_name(globals: &GlobalEnv, fallback: &Arc<str>) -> Arc<str> {
    let star_ns = globals
        .lookup_var("clojure.core", "*ns*")
        .and_then(|var| crate::env::dynamics::deref_var(&var));
    match star_ns {
        Some(Value::Namespace(ns)) => ns.get().name.clone(),
        _ => fallback.clone(),
    }
}

fn name_of(v: &Value) -> ValueResult<Arc<str>> {
    match v.unwrap_meta() {
        Value::Symbol(s) => Ok(s.get().name.clone()),
        Value::Keyword(k) => Ok(k.get().name.clone()),
        Value::Namespace(ns) => Ok(ns.get().name.clone()),
        Value::Str(s) => Ok(Arc::from(s.get().as_str())),
        other => Err(ValueError::WrongType {
            expected: "symbol, string, or namespace",
            got: other.type_name().to_string(),
        }),
    }
}

fn find(globals: &GlobalEnv, name: &str) -> Option<GcPtr<Namespace>> {
    globals.namespaces.read().unwrap().get(name).cloned()
}

/// The namespace that `v` is, or that it names.
fn the_ns(v: &Value) -> ValueResult<GcPtr<Namespace>> {
    if let Value::Namespace(ns) = v {
        return Ok(ns.clone());
    }
    let name = name_of(v)?;
    find(&context()?.0, &name)
        .ok_or_else(|| ValueError::Other(format!("No namespace: {name} found")))
}

fn assoc_vars(map: MapValue, vars: &HashMap<Arc<str>, GcPtr<Var>>) -> MapValue {
    vars.iter().fold(map, |map, (name, var)| {
        map.assoc(
            Value::symbol(Symbol::simple(name.clone())),
            Value::Var(var.clone()),
        )
    })
}

/// `(ns-interns ns)`: the vars the namespace defines, by name.
pub(super) fn ns_interns(args: &[Value]) -> ValueResult<Value> {
    let ns = the_ns(&args[0])?;
    let interns = ns.get().interns.lock().unwrap();
    Ok(Value::Map(assoc_vars(MapValue::empty(), &interns)))
}

/// `(ns-refers ns)`: the vars of other namespaces it refers to, by name.
pub(super) fn ns_refers(args: &[Value]) -> ValueResult<Value> {
    let ns = the_ns(&args[0])?;
    let refers = ns.get().refers.lock().unwrap();
    Ok(Value::Map(assoc_vars(MapValue::empty(), &refers)))
}

/// `(ns-map ns)`: every var it can name. Its own win over referred ones.
pub(super) fn ns_map(args: &[Value]) -> ValueResult<Value> {
    let ns = the_ns(&args[0])?;
    let referred = assoc_vars(MapValue::empty(), &ns.get().refers.lock().unwrap());
    let interns = ns.get().interns.lock().unwrap();
    Ok(Value::Map(assoc_vars(referred, &interns)))
}

/// `(ns-aliases ns)`: the namespaces it has an alias for, by alias.
pub(super) fn ns_aliases(args: &[Value]) -> ValueResult<Value> {
    let ns = the_ns(&args[0])?;
    let (globals, _) = context()?;
    let aliases = ns.get().aliases.lock().unwrap().clone();
    let map = aliases
        .iter()
        .filter_map(|(alias, name)| Some((alias, find(&globals, name)?)))
        .fold(MapValue::empty(), |map, (alias, target)| {
            map.assoc(
                Value::symbol(Symbol::simple(alias.clone())),
                Value::Namespace(target),
            )
        });
    Ok(Value::Map(map))
}

/// `(find-ns name)`: the namespace, or nil when there is none.
pub(super) fn find_ns(args: &[Value]) -> ValueResult<Value> {
    let name = name_of(&args[0])?;
    Ok(find(&context()?.0, &name).map_or(Value::Nil, Value::Namespace))
}

/// `(all-ns)`: a list of all namespaces.
pub(super) fn all_ns(_args: &[Value]) -> ValueResult<Value> {
    let (globals, _) = context()?;
    let namespaces = globals.namespaces.read().unwrap();
    Ok(Value::List(GcPtr::new(PersistentList::from_iter(
        namespaces.values().cloned().map(Value::Namespace),
    ))))
}

/// `(create-ns name)`: the namespace, created when there is none.
pub(super) fn create_ns(args: &[Value]) -> ValueResult<Value> {
    let name = name_of(&args[0])?;
    Ok(Value::Namespace(context()?.0.get_or_create_ns(&name)))
}

/// `(remove-ns name)`: forget the namespace. Returns nil.
pub(super) fn remove_ns(args: &[Value]) -> ValueResult<Value> {
    let name = name_of(&args[0])?;
    let (globals, _) = context()?;
    globals.namespaces.write().unwrap().remove(&name);
    Ok(Value::Nil)
}

/// The var that `sym` names in `ns`, own or referred, or nil. The prefix of a
/// qualified symbol is an alias in `ns` or the name of a namespace.
fn resolve_in(globals: &GlobalEnv, ns: &str, sym: &Value) -> ValueResult<Value> {
    let var = match sym.unwrap_meta() {
        Value::Symbol(sym) => {
            let sym = sym.get();
            match &sym.namespace {
                Some(prefix) => {
                    globals.lookup_var_in_ns(&globals.resolve_ns_part_in(ns, prefix), &sym.name)
                }
                None => globals.lookup_var_in_ns(ns, &sym.name),
            }
        }
        Value::Str(name) => globals.lookup_var_in_ns(ns, name.get()),
        other => {
            return Err(ValueError::WrongType {
                expected: "symbol or string",
                got: other.type_name().to_string(),
            });
        }
    };
    Ok(var.map_or(Value::Nil, Value::Var))
}

/// `(resolve sym)`: the var `sym` names in `*ns*`, or nil.
pub(super) fn resolve(args: &[Value]) -> ValueResult<Value> {
    let (globals, ns) = context()?;
    resolve_in(&globals, &current_ns_name(&globals, &ns), &args[0])
}

/// `(ns-resolve ns sym)`: the var `sym` names in `ns`, or nil.
pub(super) fn ns_resolve(args: &[Value]) -> ValueResult<Value> {
    let ns = the_ns(&args[0])?;
    resolve_in(&context()?.0, &ns.get().name, &args[1])
}

/// `(intern ns name)` / `(intern ns name val)`: the var `name` of `ns`, created
/// when there is none and bound to `val` when that is given. Metadata on `name`
/// goes to the var.
pub(super) fn intern(args: &[Value]) -> ValueResult<Value> {
    if args.len() > 3 {
        return Err(ValueError::ArityError {
            name: "intern".to_string(),
            expected: "2 or 3".to_string(),
            got: args.len(),
        });
    }
    let ns = the_ns(&args[0])?;
    let Value::Symbol(name) = args[1].unwrap_meta() else {
        return Err(ValueError::WrongType {
            expected: "symbol",
            got: args[1].type_name().to_string(),
        });
    };
    let name = &name.get().name;
    let var = {
        let mut interns = ns.get().interns.lock().unwrap();
        let var = interns.entry(name.clone()).or_insert_with(|| {
            #[cfg(feature = "no-gc")]
            let _static = cljrs_gc::alloc_ctx::StaticCtxGuard::new();
            GcPtr::new(Var::new(ns.get().name.clone(), name.clone()))
        });
        var.clone()
    };
    if let Value::WithMeta(_, meta) = &args[1] {
        let (globals, _) = context()?;
        globals.define_var_meta(var.get(), meta.as_ref().clone());
    }
    if let Some(value) = args.get(2) {
        var.get().bind(value.clone());
    }
    Ok(Value::Var(var))
}
