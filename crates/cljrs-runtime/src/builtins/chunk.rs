//! Chunked seqs.
//!
//! A chunked seq is a [`Value::ChunkedCons`]: a view into a realized array,
//! followed by the rest of the seq. Vectors and integer ranges produce chunks of
//! [`CHUNK_SIZE`] elements, and the seq functions in `clojure.core` preserve
//! them, so a mapping function runs a chunk at a time, as in Clojure on the JVM.

use crate::env::callback;
use cljrs_gc::{GcPtr, Trace};
use cljrs_value::collections::PersistentList;
use cljrs_value::types::{LazySeq, Thunk};
use cljrs_value::{ChunkedCons, PersistentVector, Value, ValueError, ValueResult};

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
    ChunkedCons::seq(items, rest)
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
        Ok(ChunkedCons::seq(items, rest))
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

/// The chunked seq in `value`, or an error for anything else.
fn chunked(value: &Value) -> ValueResult<&ChunkedCons> {
    match value.unwrap_meta() {
        Value::ChunkedCons(c) => Ok(c.get()),
        v => Err(ValueError::WrongType {
            expected: "chunked seq",
            got: v.type_name().to_string(),
        }),
    }
}

pub(crate) fn builtin_chunked_seq_q(args: &[Value]) -> ValueResult<Value> {
    Ok(Value::Bool(chunked(&args[0]).is_ok()))
}

pub(crate) fn builtin_chunk_first(args: &[Value]) -> ValueResult<Value> {
    let items = chunked(&args[0])?.chunk().iter().cloned();
    Ok(Value::Vector(GcPtr::new(PersistentVector::from_iter(
        items,
    ))))
}

pub(crate) fn builtin_chunk_rest(args: &[Value]) -> ValueResult<Value> {
    Ok(match chunked(&args[0])?.rest() {
        Value::Nil => Value::List(GcPtr::new(PersistentList::empty())),
        rest => rest.clone(),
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
    Ok(ChunkedCons::seq(items, args[1].clone()))
}

// The chunk steps of `map`, `filter` and `keep`. `(step f s more)` applies `f`
// to the first chunk of `s` and returns a chunk of the results followed by
// `more`. They are native to avoid an interpreted per-element loop and an
// intermediate vector. `callback::invoke` roots each result until the builtin
// returns.

pub(crate) fn builtin_chunk_map(args: &[Value]) -> ValueResult<Value> {
    let out = chunked(&args[1])?
        .chunk()
        .iter()
        .map(|x| callback::invoke(&args[0], vec![x.clone()]))
        .collect::<ValueResult<Vec<_>>>()?;
    Ok(ChunkedCons::seq(out, args[2].clone()))
}

pub(crate) fn builtin_chunk_filter(args: &[Value]) -> ValueResult<Value> {
    let items = chunked(&args[1])?.chunk();
    let mut out = Vec::with_capacity(items.len());
    for x in items {
        if !matches!(
            callback::invoke(&args[0], vec![x.clone()])?,
            Value::Nil | Value::Bool(false)
        ) {
            out.push(x.clone());
        }
    }
    Ok(ChunkedCons::seq(out, args[2].clone()))
}

pub(crate) fn builtin_chunk_keep(args: &[Value]) -> ValueResult<Value> {
    let items = chunked(&args[1])?.chunk();
    let mut out = Vec::with_capacity(items.len());
    for x in items {
        let v = callback::invoke(&args[0], vec![x.clone()])?;
        if v != Value::Nil {
            out.push(v);
        }
    }
    Ok(ChunkedCons::seq(out, args[2].clone()))
}
