//! Error propagation through Rust's infallible equality, hash, and format traits.
//!
//! A trait operation stops immediately on realization failure. Evaluation and
//! native ABI boundaries catch only this private payload. Other panics and
//! coroutine cancellation continue unwinding unchanged.
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

#[derive(Debug)]
struct Failure(String);

#[derive(Debug)]
struct WorkExhausted;

#[derive(Clone, Copy)]
struct Work {
    charge: fn(u64) -> bool,
    pending: u64,
}

const WORK_BATCH: u64 = 64;

thread_local! {
    static WORK: Cell<Option<Work>> = const { Cell::new(None) };
}
cljrs_gc::mutator_slot!("cljrs-value/NATIVE_WORK", cell WORK: Option<Work>);

struct RestoreWork(Option<Work>);
impl Drop for RestoreWork {
    fn drop(&mut self) {
        WORK.with(|work| work.set(self.0));
    }
}

/// Run a native traversal with an amortized execution-credit checkpoint.
/// The checkpoint must only be installed at a boundary safe to unwind.
pub fn with_work<T>(
    charge: fn(u64) -> bool,
    operation: impl FnOnce() -> T,
) -> crate::ValueResult<T> {
    #[cfg(panic = "abort")]
    {
        let value = operation();
        if charge(0) {
            Ok(value)
        } else {
            Err(crate::ValueError::GasExhausted)
        }
    }
    #[cfg(panic = "unwind")]
    {
        let state = Work { charge, pending: 0 };
        let _restore = RestoreWork(WORK.with(|work| work.replace(Some(state))));
        match catch_unwind(AssertUnwindSafe(operation)) {
            Ok(value) => {
                let remaining = WORK.with(|work| work.get().map_or(0, |state| state.pending));
                if charge(remaining) {
                    Ok(value)
                } else {
                    Err(crate::ValueError::GasExhausted)
                }
            }
            Err(payload) => match payload.downcast::<WorkExhausted>() {
                Ok(_) => Err(crate::ValueError::GasExhausted),
                Err(payload) => resume_unwind(payload),
            },
        }
    }
}

/// Account for a visited value or collection slot, once per 64 visits.
#[inline]
pub(crate) fn check_work() {
    if !try_check_work() {
        resume_exhausted();
    }
}

/// Like `check_work`, but leaves unwinding to the caller after releasing locks.
#[inline]
pub(crate) fn try_check_work() -> bool {
    WORK.with(|work| {
        let Some(mut state) = work.get() else {
            return true;
        };
        state.pending += 1;
        if state.pending == WORK_BATCH {
            state.pending = 0;
            work.set(Some(state));
            return (state.charge)(WORK_BATCH);
        }
        work.set(Some(state));
        true
    })
}

/// Run an operation that can realize a lazy sequence through a Rust trait.
/// Ordinary panics and coroutine cancellation are not converted to errors.
pub fn catch<T>(operation: impl FnOnce() -> T) -> Result<T, String> {
    catch_value(operation).map_err(|error| error.to_string())
}

/// Catch trait failures while preserving execution-credit exhaustion.
pub fn catch_value<T>(operation: impl FnOnce() -> T) -> crate::ValueResult<T> {
    match catch_unwind(AssertUnwindSafe(operation)) {
        Ok(value) => Ok(value),
        Err(payload) => match payload.downcast::<Failure>() {
            Ok(error) => Err(crate::ValueError::Other(error.0)),
            Err(payload) => match payload.downcast::<WorkExhausted>() {
                Ok(_) => Err(crate::ValueError::GasExhausted),
                Err(payload) => resume_unwind(payload),
            },
        },
    }
}

/// Continue an execution-credit failure through an infallible trait bridge.
pub fn resume_exhausted() -> ! {
    resume_unwind(Box::new(WorkExhausted))
}

/// Realize for an infallible trait. Callers must use `catch` at their boundary.
pub(crate) fn for_trait(sequence: &crate::LazySeq) -> crate::Value {
    // User callbacks may mutate collections or hold locks. Do not propagate
    // the traversal's unwinding checkpoint into those callbacks.
    let result = {
        let _restore = RestoreWork(WORK.with(|work| work.replace(None)));
        sequence.try_realize()
    };
    match result {
        Ok(value) => value,
        // Cancellation keeps its own payload, caught by `parking::catch_cancelled`.
        Err(crate::ValueError::Cancelled) => crate::parking::resume_cancelled(),
        #[cfg(panic = "unwind")]
        Err(crate::ValueError::GasExhausted) => resume_exhausted(),
        #[cfg(panic = "abort")]
        Err(crate::ValueError::GasExhausted) => crate::Value::Nil,
        // The payload must be `Send`, so a thrown value is reduced to its message.
        Err(crate::ValueError::Thrown(crate::Value::Error(error))) => {
            resume_unwind(Box::new(Failure(error.get().message())))
        }
        Err(error) => resume_unwind(Box::new(Failure(error.to_string()))),
    }
}

/// Stop recursive native code (printing, equality, hashing, comparison) before
/// it reaches the running fiber's guard page. These paths never reach an
/// interpreter safepoint, so they probe the stack themselves and fail through
/// the same payload as a realization error, caught by `catch`.
#[inline]
pub fn check_stack() {
    if let Some(remaining) = cljrs_gc::fiber::native_stack_low() {
        stack_exhausted(remaining)
    }
}

#[cold]
#[inline(never)]
fn stack_exhausted(remaining: usize) -> ! {
    resume_unwind(Box::new(Failure(format!(
        "stack overflow in native code: value nested too deeply \
         ({remaining} bytes of fiber stack remaining)"
    ))))
}

/// True for scalar values whose equality, hash, and display cannot run user code.
/// This is conservative: composite and mutable values use the rooted slow path.
pub fn is_inert(value: &crate::Value) -> bool {
    use crate::Value;
    matches!(
        value.unwrap_meta(),
        Value::Nil
            | Value::Bool(_)
            | Value::Long(_)
            | Value::Double(_)
            | Value::Char(_)
            | Value::Str(_)
            | Value::Keyword(_)
            | Value::Symbol(_)
            | Value::BigInt(_)
            | Value::BigDecimal(_)
            | Value::Ratio(_)
            | Value::Uuid(_)
            | Value::Pattern(_)
    )
}
