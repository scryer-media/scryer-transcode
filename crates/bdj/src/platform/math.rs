//! `java.lang.Math`.

use super::Natives;
use crate::vm::Vm;
use crate::vm::flow::Outcome;
use crate::vm::value::{Arguments, Value};

/// The next pseudo-random number of the run. The seed is fixed, so a run
/// repeats exactly.
pub(super) fn random(vm: &mut Vm) -> u64 {
    vm.random ^= vm.random << 13;
    vm.random ^= vm.random >> 7;
    vm.random ^= vm.random << 17;
    vm.random
}

fn real(value: f64) -> Outcome {
    Ok(Value::Double(value))
}

const MATH: &[(&str, &str, super::NativeFn)] = &[
    ("abs", "(I)", |_, a| Ok(Value::Int(a.int(0).wrapping_abs()))),
    ("abs", "(J)", |_, a| Ok(Value::Long(a.long(0).wrapping_abs()))),
    ("abs", "(F)", |_, a| Ok(Value::Float(a.float(0).abs()))),
    ("abs", "(D)", |_, a| real(a.double(0).abs())),
    ("max", "(II)", |_, a| Ok(Value::Int(a.int(0).max(a.int(1))))),
    ("max", "(JJ)", |_, a| Ok(Value::Long(a.long(0).max(a.long(1))))),
    ("max", "(FF)", |_, a| Ok(Value::Float(if a.float(0).is_nan() || a.float(1).is_nan() { f32::NAN } else { a.float(0).max(a.float(1)) }))),
    ("max", "(DD)", |_, a| real(if a.double(0).is_nan() || a.double(1).is_nan() { f64::NAN } else { a.double(0).max(a.double(1)) })),
    ("min", "(II)", |_, a| Ok(Value::Int(a.int(0).min(a.int(1))))),
    ("min", "(JJ)", |_, a| Ok(Value::Long(a.long(0).min(a.long(1))))),
    ("min", "(FF)", |_, a| Ok(Value::Float(if a.float(0).is_nan() || a.float(1).is_nan() { f32::NAN } else { a.float(0).min(a.float(1)) }))),
    ("min", "(DD)", |_, a| real(if a.double(0).is_nan() || a.double(1).is_nan() { f64::NAN } else { a.double(0).min(a.double(1)) })),
    ("round", "(F)", |_, a| Ok(Value::Int((f64::from(a.float(0)) + 0.5).floor() as i32))),
    ("round", "(D)", |_, a| Ok(Value::Long((a.double(0) + 0.5).floor() as i64))),
    ("floor", "", |_, a| real(a.double(0).floor())),
    ("ceil", "", |_, a| real(a.double(0).ceil())),
    ("rint", "", |_, a| real(a.double(0).round_ties_even())),
    ("sqrt", "", |_, a| real(a.double(0).sqrt())),
    ("pow", "", |_, a| real(a.double(0).powf(a.double(1)))),
    ("exp", "", |_, a| real(a.double(0).exp())),
    ("log", "", |_, a| real(a.double(0).ln())),
    ("sin", "", |_, a| real(a.double(0).sin())),
    ("cos", "", |_, a| real(a.double(0).cos())),
    ("tan", "", |_, a| real(a.double(0).tan())),
    ("asin", "", |_, a| real(a.double(0).asin())),
    ("acos", "", |_, a| real(a.double(0).acos())),
    ("atan", "", |_, a| real(a.double(0).atan())),
    ("atan2", "", |_, a| real(a.double(0).atan2(a.double(1)))),
    ("toRadians", "", |_, a| real(a.double(0).to_radians())),
    ("toDegrees", "", |_, a| real(a.double(0).to_degrees())),
    ("random", "", |vm, _| {
        let bits = random(vm) >> 11;
        real(bits as f64 / (1u64 << 53) as f64)
    }),
];

pub(super) const NATIVES: Natives = &[("java/lang/Math", MATH), ("java/lang/StrictMath", MATH)];
