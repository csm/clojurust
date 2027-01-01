//! Native implementations for the set algebra of `clojure.set`; the functions
//! over relations are in `clojure/set.cljrs`.
//!
//! As in Clojure, nil stands for the empty set, and a result is derived from
//! one of the arguments, whose type (hash or sorted) and metadata it keeps.

use std::sync::Arc;

use crate::register_fns;
use cljrs_gc::GcPtr;
use cljrs_value::value::SetValue;
use cljrs_value::{Arity, MapValue, Value, ValueError, ValueResult};

pub fn register(globals: &Arc<cljrs_runtime::env::env::GlobalEnv>, ns: &str) {
    register_fns!(
        globals,
        ns,
        [
            ("union", Arity::Variadic { min: 0 }, union),
            ("intersection", Arity::Variadic { min: 1 }, intersection),
            ("difference", Arity::Variadic { min: 1 }, difference),
            ("subset?", Arity::Fixed(2), subset_q),
            ("superset?", Arity::Fixed(2), superset_q),
            ("map-invert", Arity::Fixed(1), map_invert),
        ]
    );
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// A set argument, `None` for nil.
fn set_arg(v: &Value) -> ValueResult<Option<&SetValue>> {
    match v.unwrap_meta() {
        Value::Nil => Ok(None),
        Value::Set(s) => Ok(Some(s)),
        other => Err(ValueError::WrongType {
            expected: "set",
            got: other.type_name().to_string(),
        }),
    }
}

fn set_args(args: &[Value]) -> ValueResult<Vec<Option<&SetValue>>> {
    args.iter().map(set_arg).collect()
}

fn count(set: Option<&SetValue>) -> usize {
    set.map_or(0, SetValue::count)
}

/// `set` as a value with the metadata of `source`, the argument it comes from.
fn derived_from(source: &Value, set: SetValue) -> Value {
    match source.get_meta() {
        Some(meta) => Value::Set(set).with_meta(meta.clone()),
        None => Value::Set(set),
    }
}

fn with_all<'a>(set: &SetValue, added: impl Iterator<Item = &'a Value>) -> ValueResult<SetValue> {
    Ok(match set {
        SetValue::Hash(s) => {
            let mut out = s.get().clone();
            for v in added {
                out.conj_mut(v.clone());
            }
            SetValue::Hash(GcPtr::new(out))
        }
        SetValue::Sorted(s) => {
            let mut out = s.get().clone();
            for v in added {
                out.try_conj_mut(v.clone())?;
            }
            SetValue::Sorted(GcPtr::new(out))
        }
    })
}

fn without_all<'a>(set: &SetValue, removed: impl Iterator<Item = &'a Value>) -> SetValue {
    match set {
        SetValue::Hash(s) => {
            let rest = removed.fold(s.get().clone(), |out, v| out.disj(v));
            SetValue::Hash(GcPtr::new(rest))
        }
        SetValue::Sorted(s) => {
            let rest = removed.fold(s.get().clone(), |out, v| out.disj(v));
            SetValue::Sorted(GcPtr::new(rest))
        }
    }
}

// ── Implementations ───────────────────────────────────────────────────────────

/// `(union s1 s2 ...)` — the largest set, with the elements of the others.
fn union(args: &[Value]) -> ValueResult<Value> {
    let sets = set_args(args)?;
    // `max_by_key` gives the last maximum, so go backwards to get the first.
    let Some(base) = (0..sets.len()).rev().max_by_key(|&i| count(sets[i])) else {
        return Ok(Value::Set(SetValue::empty()));
    };
    let Some(largest) = sets[base] else {
        return Ok(Value::Nil);
    };
    let (before, after) = (&sets[..base], &sets[base + 1..]);
    let others = before.iter().chain(after).copied().flatten();
    let result = with_all(largest, others.flat_map(SetValue::iter))?;
    Ok(derived_from(&args[base], result))
}

/// `(intersection s1 s2 ...)` — the smallest set, without the elements that
/// are not in every other set.
fn intersection(args: &[Value]) -> ValueResult<Value> {
    let sets = set_args(args)?;
    let smallest = (0..sets.len()).min_by_key(|&i| count(sets[i]));
    let Some((base, set)) = smallest.and_then(|i| Some((i, sets[i]?))) else {
        return Ok(Value::Nil);
    };
    let in_all = |v: &Value| sets.iter().flatten().all(|s| s.contains(v));
    let result = without_all(set, set.iter().filter(|v| !in_all(v)));
    Ok(derived_from(&args[base], result))
}

/// `(difference s1 s2 ...)` — `s1` without the elements of the other sets.
fn difference(args: &[Value]) -> ValueResult<Value> {
    let sets = set_args(args)?;
    let Some(first) = sets[0] else {
        return Ok(Value::Nil);
    };
    let removed = sets[1..].iter().copied().flatten().flat_map(|other| {
        // Walk the smaller of the two sets.
        if other.count() < first.count() {
            other.iter()
        } else {
            Box::new(first.iter().filter(|v| other.contains(v)))
        }
    });
    Ok(derived_from(&args[0], without_all(first, removed)))
}

fn is_subset(sub: &Value, sup: &Value) -> ValueResult<Value> {
    let (sub, sup) = (set_arg(sub)?, set_arg(sup)?);
    let in_sup = |v: &Value| sup.is_some_and(|sup| sup.contains(v));
    let result = count(sub) <= count(sup) && sub.is_none_or(|sub| sub.iter().all(in_sup));
    Ok(Value::Bool(result))
}

/// `(subset? s1 s2)` — true if every element of s1 is in s2.
fn subset_q(args: &[Value]) -> ValueResult<Value> {
    is_subset(&args[0], &args[1])
}

/// `(superset? s1 s2)` — true if s1 contains every element of s2.
fn superset_q(args: &[Value]) -> ValueResult<Value> {
    is_subset(&args[1], &args[0])
}

/// `(map-invert m)` — return map with keys and vals swapped.
fn map_invert(args: &[Value]) -> ValueResult<Value> {
    match args[0].unwrap_meta() {
        Value::Nil => Ok(Value::Map(MapValue::empty())),
        Value::Map(m) => {
            let mut result = MapValue::empty();
            m.for_each(|k, v| {
                result = result.assoc(v.clone(), k.clone());
            });
            Ok(Value::Map(result))
        }
        other => Err(ValueError::WrongType {
            expected: "map",
            got: other.type_name().to_string(),
        }),
    }
}
