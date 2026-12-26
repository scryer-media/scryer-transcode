//! Values, and the small hasher the machine's tables use.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

/// A reference to a heap object; [`Ref::NULL`] is Java's `null`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Ref(pub u32);

impl Ref {
    pub const NULL: Ref = Ref(0);

    pub fn is_null(self) -> bool {
        self.0 == 0
    }
}

/// One Java value. `Nothing` fills the second slot of a wide local variable
/// and is what a `void` method returns.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum Value {
    #[default]
    Nothing,
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    Ref(Ref),
    /// Where a subroutine returns to.
    ReturnTo(u32),
}

pub(crate) const NULL: Value = Value::Ref(Ref::NULL);

impl Value {
    pub fn is_wide(self) -> bool {
        matches!(self, Value::Long(_) | Value::Double(_))
    }

    pub fn of(flag: bool) -> Value {
        Value::Int(i32::from(flag))
    }
}

/// The arguments of a platform call. The caller took them off the operand
/// stack by the method's descriptor; a value of another type reads as zero.
pub(crate) trait Arguments {
    fn int(&self, index: usize) -> i32;
    fn long(&self, index: usize) -> i64;
    fn float(&self, index: usize) -> f32;
    fn double(&self, index: usize) -> f64;
    fn at(&self, index: usize) -> Ref;
    fn value(&self, index: usize) -> Value;
    fn this(&self) -> Ref {
        self.at(0)
    }
    fn flag(&self, index: usize) -> bool {
        self.int(index) != 0
    }
}

impl Arguments for [Value] {
    fn int(&self, index: usize) -> i32 {
        if let Some(Value::Int(value)) = self.get(index) { *value } else { 0 }
    }

    fn long(&self, index: usize) -> i64 {
        if let Some(Value::Long(value)) = self.get(index) { *value } else { 0 }
    }

    fn float(&self, index: usize) -> f32 {
        if let Some(Value::Float(value)) = self.get(index) { *value } else { 0.0 }
    }

    fn double(&self, index: usize) -> f64 {
        if let Some(Value::Double(value)) = self.get(index) { *value } else { 0.0 }
    }

    fn at(&self, index: usize) -> Ref {
        if let Some(Value::Ref(value)) = self.get(index) { *value } else { Ref::NULL }
    }

    fn value(&self, index: usize) -> Value {
        self.get(index).copied().unwrap_or_default()
    }
}

/// A multiplicative hasher without a random seed, so that a run is the same
/// every time. Its keys are small numbers the machine hands out itself.
#[derive(Clone, Copy, Default)]
pub(crate) struct Mixer(u64);

impl Hasher for Mixer {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(u64::from(*byte));
        }
    }

    fn write_u32(&mut self, value: u32) {
        self.write_u64(u64::from(value));
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
}

pub(crate) type Map<K, V> = HashMap<K, V, BuildHasherDefault<Mixer>>;
