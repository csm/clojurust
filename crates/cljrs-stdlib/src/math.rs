//! Native implementations for `clojure.math`.
//!
//! Each function follows its `java.lang.Math` counterpart, including the edge
//! cases where Rust's `f64` methods differ: `pow` of 1 and NaN, `signum` of
//! zero, `round` ties, and overflow in the `-exact` functions.

use std::sync::Arc;

use crate::register_fns;
use cljrs_runtime::builtins::builtins::numeric_as_f64;
use cljrs_runtime::builtins::util::numeric_as_i64;
use cljrs_value::{Arity, Value, ValueError, ValueResult};

pub fn register(globals: &Arc<cljrs_runtime::env::env::GlobalEnv>, ns: &str) {
    register_fns!(
        globals,
        ns,
        [
            ("sin", Arity::Fixed(1), |a| unary(a, f64::sin)),
            ("cos", Arity::Fixed(1), |a| unary(a, f64::cos)),
            ("tan", Arity::Fixed(1), |a| unary(a, f64::tan)),
            ("asin", Arity::Fixed(1), |a| unary(a, f64::asin)),
            ("acos", Arity::Fixed(1), |a| unary(a, f64::acos)),
            ("atan", Arity::Fixed(1), |a| unary(a, f64::atan)),
            ("atan2", Arity::Fixed(2), |a| binary(a, f64::atan2)),
            ("sinh", Arity::Fixed(1), |a| unary(a, f64::sinh)),
            ("cosh", Arity::Fixed(1), |a| unary(a, f64::cosh)),
            ("tanh", Arity::Fixed(1), |a| unary(a, f64::tanh)),
            ("to-radians", Arity::Fixed(1), |a| unary(a, f64::to_radians)),
            ("to-degrees", Arity::Fixed(1), |a| unary(a, f64::to_degrees)),
            ("exp", Arity::Fixed(1), |a| unary(a, f64::exp)),
            ("expm1", Arity::Fixed(1), |a| unary(a, f64::exp_m1)),
            ("log", Arity::Fixed(1), |a| unary(a, f64::ln)),
            ("log10", Arity::Fixed(1), |a| unary(a, f64::log10)),
            ("log1p", Arity::Fixed(1), |a| unary(a, f64::ln_1p)),
            ("pow", Arity::Fixed(2), |a| binary(a, pow)),
            ("sqrt", Arity::Fixed(1), |a| unary(a, f64::sqrt)),
            ("cbrt", Arity::Fixed(1), |a| unary(a, f64::cbrt)),
            ("hypot", Arity::Fixed(2), |a| binary(a, f64::hypot)),
            ("ceil", Arity::Fixed(1), |a| unary(a, f64::ceil)),
            ("floor", Arity::Fixed(1), |a| unary(a, f64::floor)),
            ("rint", Arity::Fixed(1), |a| unary(a, f64::round_ties_even)),
            ("round", Arity::Fixed(1), |a| {
                Ok(Value::Long(round(numeric_as_f64(&a[0])?)))
            }),
            ("signum", Arity::Fixed(1), |a| unary(a, signum)),
            ("copy-sign", Arity::Fixed(2), |a| binary(a, f64::copysign)),
            ("IEEE-remainder", Arity::Fixed(2), |a| binary(
                a,
                ieee_remainder
            )),
            ("ulp", Arity::Fixed(1), |a| unary(a, ulp)),
            ("next-up", Arity::Fixed(1), |a| unary(a, f64::next_up)),
            ("next-down", Arity::Fixed(1), |a| unary(a, f64::next_down)),
            ("next-after", Arity::Fixed(2), |a| binary(a, next_after)),
            ("get-exponent", Arity::Fixed(1), |a| {
                Ok(Value::Long(get_exponent(numeric_as_f64(&a[0])?)))
            }),
            ("scalb", Arity::Fixed(2), |a| {
                let n = i32::try_from(integer(&a[1])?)
                    .map_err(|_| ValueError::Other("integer overflow".into()))?;
                Ok(Value::Double(scalb(numeric_as_f64(&a[0])?, n.into())))
            }),
            ("add-exact", Arity::Fixed(2), |a| {
                exact(integer(&a[0])?.checked_add(integer(&a[1])?))
            }),
            ("subtract-exact", Arity::Fixed(2), |a| {
                exact(integer(&a[0])?.checked_sub(integer(&a[1])?))
            }),
            ("multiply-exact", Arity::Fixed(2), |a| {
                exact(integer(&a[0])?.checked_mul(integer(&a[1])?))
            }),
            ("increment-exact", Arity::Fixed(1), |a| {
                exact(integer(&a[0])?.checked_add(1))
            }),
            ("decrement-exact", Arity::Fixed(1), |a| {
                exact(integer(&a[0])?.checked_sub(1))
            }),
            ("negate-exact", Arity::Fixed(1), |a| {
                exact(integer(&a[0])?.checked_neg())
            }),
            ("floor-div", Arity::Fixed(2), |a| {
                floor_div(integer(&a[0])?, integer(&a[1])?)
            }),
            ("floor-mod", Arity::Fixed(2), |a| {
                floor_mod(integer(&a[0])?, integer(&a[1])?)
            }),
        ]
    );
}

// ── Arguments and results ─────────────────────────────────────────────────────

fn unary(args: &[Value], f: fn(f64) -> f64) -> ValueResult<Value> {
    Ok(Value::Double(f(numeric_as_f64(&args[0])?)))
}

fn binary(args: &[Value], f: fn(f64, f64) -> f64) -> ValueResult<Value> {
    Ok(Value::Double(f(
        numeric_as_f64(&args[0])?,
        numeric_as_f64(&args[1])?,
    )))
}

/// A double as a long, truncated. As `RT.longCast` does, it takes 2^63 as the
/// greatest long and NaN as 0.
fn long_cast(d: f64) -> ValueResult<i64> {
    if d < i64::MIN as f64 || d > i64::MAX as f64 {
        return Err(ValueError::Other(format!(
            "Value out of range for long: {d:?}"
        )));
    }
    Ok(d as i64)
}

/// A long argument. `numeric_as_i64` also converts strings, chars and booleans,
/// which are not numbers here, and clamps a double that is out of range.
fn integer(v: &Value) -> ValueResult<i64> {
    match v {
        Value::Double(d) => long_cast(*d),
        Value::Str(_) | Value::Char(_) | Value::Bool(_) => Err(ValueError::WrongType {
            expected: "number",
            got: v.type_name().to_string(),
        }),
        _ => numeric_as_i64(v),
    }
}

fn exact(result: Option<i64>) -> ValueResult<Value> {
    result
        .map(Value::Long)
        .ok_or_else(|| ValueError::Other("long overflow".into()))
}

// ── Doubles ───────────────────────────────────────────────────────────────────

/// C's `pow` answers 1 for `1^NaN` and `(±1)^±∞`; Java answers NaN.
fn pow(a: f64, b: f64) -> f64 {
    if b.is_nan() || (b.is_infinite() && a.abs() == 1.0) {
        f64::NAN
    } else {
        a.powf(b)
    }
}

/// The closest long, ties toward positive infinity. NaN is 0, and a value out
/// of range is the nearest long. Adding 0.5 first would round
/// 0.49999999999999994 up.
fn round(a: f64) -> i64 {
    let floor = a.floor();
    let rounded = if a - floor >= 0.5 { floor + 1.0 } else { floor };
    rounded as i64
}

/// Zero keeps its sign and NaN stays NaN.
fn signum(d: f64) -> f64 {
    if d == 0.0 { d } else { d.signum() }
}

/// `x - n*y` for the integer `n` nearest to `x/y`, ties to even. The result is
/// exact: `%` is, and so are the subtractions, whose operands are within a
/// factor of two.
fn ieee_remainder(x: f64, y: f64) -> f64 {
    if x.is_nan() || y.is_nan() || x.is_infinite() || y == 0.0 {
        return f64::NAN;
    }
    let y = y.abs();
    // Reducing by 2y keeps the parity of n.
    let mut r = if y <= f64::MAX / 2.0 { x % (y + y) } else { x }.abs();
    if r == y {
        return 0.0_f64.copysign(x);
    }
    // Compare doubled values when halving y could lose a bit.
    let above_half = |r: f64| {
        if y < 2.0 * f64::MIN_POSITIVE {
            (r + r).partial_cmp(&y)
        } else {
            r.partial_cmp(&(0.5 * y))
        }
    };
    if above_half(r).is_some_and(|o| o.is_gt()) {
        r -= y;
        if above_half(r).is_some_and(|o| o.is_ge()) {
            r -= y;
        }
    }
    if x.is_sign_negative() { -r } else { r }
}

/// The distance from `d` to the next double of larger magnitude.
fn ulp(d: f64) -> f64 {
    let d = d.abs();
    if d == f64::MAX {
        d - d.next_down()
    } else if d.is_infinite() {
        d
    } else {
        d.next_up() - d
    }
}

fn next_after(start: f64, direction: f64) -> f64 {
    if start.is_nan() || direction.is_nan() {
        f64::NAN
    } else if start == direction {
        direction
    } else if start < direction {
        start.next_up()
    } else {
        start.next_down()
    }
}

/// The unbiased exponent: -1023 for zero and subnormals, 1024 for NaN and
/// infinity.
fn get_exponent(d: f64) -> i64 {
    ((d.to_bits() >> 52) & 0x7ff) as i64 - 1023
}

/// `d * 2^n`, rounded once. A single factor cannot reach every exponent, so
/// large scales go in steps; the downward steps stay 53 bits above the
/// subnormal range so that only the last multiplication rounds.
fn scalb(d: f64, n: i64) -> f64 {
    const UP: i64 = 1023;
    const DOWN: i64 = -1022 + 53;
    let power = |e: i64| f64::from_bits(((e + 1023) as u64) << 52);
    let mut n = n.clamp(-2200, 2200);
    let mut d = d;
    while n > UP {
        d *= power(UP);
        n -= UP;
    }
    while n < -1022 {
        d *= power(DOWN);
        n -= DOWN;
    }
    d * power(n)
}

// ── Longs ─────────────────────────────────────────────────────────────────────

fn divisor(y: i64) -> ValueResult<i64> {
    if y == 0 {
        Err(ValueError::Other("Divide by zero".into()))
    } else {
        Ok(y)
    }
}

/// Division rounding toward negative infinity. `Long.MIN_VALUE / -1` wraps, as
/// in Java.
fn floor_div(x: i64, y: i64) -> ValueResult<Value> {
    let y = divisor(y)?;
    let q = x.wrapping_div(y);
    let inexact = x.wrapping_rem(y) != 0;
    Ok(Value::Long(if inexact && (x < 0) != (y < 0) {
        q - 1
    } else {
        q
    }))
}

/// The modulus that goes with [`floor_div`]; it has the sign of `y`.
fn floor_mod(x: i64, y: i64) -> ValueResult<Value> {
    let y = divisor(y)?;
    let r = x.wrapping_rem(y);
    Ok(Value::Long(if r != 0 && (r < 0) != (y < 0) {
        r + y
    } else {
        r
    }))
}
