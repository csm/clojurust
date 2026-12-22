//! Chunked seqs.
//!
//! A chunk is a run of ordinary cons cells marked with
//! [`CljxCons::chunk_len`]. Vectors and integer ranges produce chunks of
//! [`CHUNK_SIZE`] elements, and the seq functions in `clojure.core` preserve
//! them, so a mapping function runs a chunk at a time, as in Clojure on the JVM.

use crate::env::callback;
use cljrs_gc::{GcPtr, Trace};
use cljrs_value::collections::PersistentList;
use cljrs_value::types::{LazySeq, Thunk};
use cljrs_value::{CljxCons, PersistentVector, Value, ValueError, ValueResult};

/// Elements per chunk in the seqs that the runtime produces.
pub const CHUNK_SIZE: usize = 32;

fn lazy(thunk: impl Thunk + 'static) -> Value {
    Value::LazySeq(GcPtr::new_isolated(LazySeq::new(Box::new(thunk))))
}

/// The chunked seq of a vector, or nil when it is empty. Only the first chunk
/// is built now; the rest are built as the seq is walked.
pub fn vector_seq(vector: &GcPtr<PersistentVector>) -> Value {
    vector_chunk(vector, 0)
}

fn vector_chunk(vector: &GcPtr<PersistentVector>, start: usize) -> Value {
    let count = vector.get().count();
    let end = count.min(start + CHUNK_SIZE);
    let items: Vec<Value> = (start..end)
        .filter_map(|i| vector.get().nth(i).cloned())
        .collect();
    let rest = if end < count {
        lazy(VectorThunk {
            vector: vector.clone(),
            start: end,
        })
    } else {
        Value::Nil
    };
    CljxCons::chunk(items, rest)
}

#[derive(Debug)]
struct VectorThunk {
    vector: GcPtr<PersistentVector>,
    start: usize,
}

impl Trace for VectorThunk {
    fn trace(&self, visitor: &mut cljrs_gc::MarkVisitor) {
        use cljrs_gc::GcVisitor as _;
        visitor.visit(&self.vector);
    }
}

impl Thunk for VectorThunk {
    fn force(&self) -> ValueResult<Value> {
        Ok(vector_chunk(&self.vector, self.start))
    }
}

/// A lazy, chunked range over `i64`. `step` must not be zero.
#[derive(Debug, Clone, Copy)]
struct LongRangeThunk {
    start: i64,
    end: i64,
    step: i64,
}

impl Trace for LongRangeThunk {
    fn trace(&self, _: &mut cljrs_gc::MarkVisitor) {}
}

impl Thunk for LongRangeThunk {
    fn force(&self) -> ValueResult<Value> {
        let Self { start, end, step } = *self;
        let in_range = |i: i64| {
            if step > 0 { i < end } else { i > end }
        };
        let mut items = Vec::with_capacity(CHUNK_SIZE);
        let mut next = Some(start).filter(|&i| in_range(i));
        while let Some(i) = next {
            if items.len() == CHUNK_SIZE {
                break;
            }
            items.push(Value::Long(i));
            // Overflow means the next element would be past `end`.
            next = i.checked_add(step).filter(|&i| in_range(i));
        }
        let rest = match next {
            Some(start) => lazy(LongRangeThunk { start, end, step }),
            None => Value::Nil,
        };
        Ok(CljxCons::chunk(items, rest))
    }
}

/// `(long-range* start end step)`: a chunked lazy range when all three
/// arguments are longs and `step` is not zero, else nil so that `range` takes
/// its general path.
pub(crate) fn builtin_long_range(args: &[Value]) -> ValueResult<Value> {
    Ok(match (&args[0], &args[1], &args[2]) {
        (&Value::Long(start), &Value::Long(end), &Value::Long(step)) if step != 0 => {
            lazy(LongRangeThunk { start, end, step })
        }
        _ => Value::Nil,
    })
}

/// The cell that starts a chunk, or an error for anything else.
fn chunked_cell(value: &Value) -> ValueResult<&GcPtr<CljxCons>> {
    match value.unwrap_meta() {
        Value::Cons(c) if c.get().chunk_len > 0 => Ok(c),
        v => Err(ValueError::WrongType {
            expected: "chunked seq",
            got: v.type_name().to_string(),
        }),
    }
}

/// Split a chunked seq into its first chunk and what follows it.
pub(crate) fn split_chunk(value: &Value) -> ValueResult<(Vec<Value>, Value)> {
    let cell = chunked_cell(value)?.get();
    let len = cell.chunk_len;
    let mut items = Vec::with_capacity(len);
    items.push(cell.head.clone());
    let mut tail = cell.tail.clone();
    for _ in 1..len {
        let Value::Cons(c) = tail else {
            return Err(ValueError::Other("truncated chunk".into()));
        };
        items.push(c.get().head.clone());
        tail = c.get().tail.clone();
    }
    Ok((items, tail))
}

pub(crate) fn builtin_chunked_seq_q(args: &[Value]) -> ValueResult<Value> {
    Ok(Value::Bool(chunked_cell(&args[0]).is_ok()))
}

pub(crate) fn builtin_chunk_first(args: &[Value]) -> ValueResult<Value> {
    let (items, _) = split_chunk(&args[0])?;
    Ok(Value::Vector(GcPtr::new(PersistentVector::from_iter(
        items,
    ))))
}

pub(crate) fn builtin_chunk_rest(args: &[Value]) -> ValueResult<Value> {
    let (_, rest) = split_chunk(&args[0])?;
    Ok(match rest {
        Value::Nil => Value::List(GcPtr::new(PersistentList::empty())),
        rest => rest,
    })
}

/// `(chunk-cons chunk rest)`: `chunk` is a vector, as `chunk` and
/// `chunk-first` return.
pub(crate) fn builtin_chunk_cons(args: &[Value]) -> ValueResult<Value> {
    let Value::Vector(chunk) = args[0].unwrap_meta() else {
        return Err(ValueError::WrongType {
            expected: "chunk",
            got: args[0].type_name().to_string(),
        });
    };
    let items: Vec<Value> = chunk.get().iter().cloned().collect();
    Ok(CljxCons::chunk(items, args[1].clone()))
}

// The chunk steps of `map`, `filter` and `keep`: each applies a function to a
// whole chunk and returns the results as a new chunk. They are native because
// an interpreted per-element loop costs several times as much as the call.
// `callback::invoke` roots each result until the builtin returns.

/// The function and the items of a `(step f chunk)` call.
fn chunk_args(args: &[Value]) -> ValueResult<(&Value, impl Iterator<Item = &Value>)> {
    let Value::Vector(chunk) = args[1].unwrap_meta() else {
        return Err(ValueError::WrongType {
            expected: "chunk",
            got: args[1].type_name().to_string(),
        });
    };
    Ok((&args[0], chunk.get().iter()))
}

fn new_chunk(items: Vec<Value>) -> Value {
    Value::Vector(GcPtr::new(PersistentVector::from_iter(items)))
}

pub(crate) fn builtin_chunk_map(args: &[Value]) -> ValueResult<Value> {
    let (f, items) = chunk_args(args)?;
    let out = items
        .map(|x| callback::invoke(f, vec![x.clone()]))
        .collect::<ValueResult<Vec<_>>>()?;
    Ok(new_chunk(out))
}

pub(crate) fn builtin_chunk_filter(args: &[Value]) -> ValueResult<Value> {
    let (pred, items) = chunk_args(args)?;
    let mut out = Vec::new();
    for x in items {
        if !matches!(
            callback::invoke(pred, vec![x.clone()])?,
            Value::Nil | Value::Bool(false)
        ) {
            out.push(x.clone());
        }
    }
    Ok(new_chunk(out))
}

pub(crate) fn builtin_chunk_keep(args: &[Value]) -> ValueResult<Value> {
    let (f, items) = chunk_args(args)?;
    let mut out = Vec::new();
    for x in items {
        let v = callback::invoke(f, vec![x.clone()])?;
        if v != Value::Nil {
            out.push(v);
        }
    }
    Ok(new_chunk(out))
}
