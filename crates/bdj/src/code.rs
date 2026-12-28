//! Bytecode decoded into fixed-size operations.
//!
//! Decoding checks everything that can be checked without running: every
//! jump lands on an instruction, every local index is inside the frame, no
//! instruction is cut off. Operand types and stack depth are checked while
//! running, so no separate verifier is needed. The decoded form is at most
//! one operation per code byte.

use crate::bytes::{Ended, Reader};
use crate::classfile::{Body, Kind};
use crate::error::CodeFault;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cond {
    Eq,
    Ne,
    Lt,
    Ge,
    Gt,
    Le,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Math {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bits {
    Shl,
    Shr,
    Ushr,
    And,
    Or,
    Xor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Conversion {
    I2L,
    I2F,
    I2D,
    L2I,
    L2F,
    L2D,
    F2I,
    F2L,
    F2D,
    D2I,
    D2L,
    D2F,
    I2B,
    I2C,
    I2S,
}

/// One operation. Jump targets are operation indexes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Op {
    Nop,
    Null,
    Int(i32),
    Long(i32),
    Float(i32),
    Double(i32),
    Constant(u16),
    Load(u16),
    Store(u16),
    ArrayLoad(Kind),
    ArrayStore(Kind),
    Pop,
    Pop2,
    Dup,
    DupX1,
    DupX2,
    Dup2,
    Dup2X1,
    Dup2X2,
    Swap,
    IntMath(Math),
    LongMath(Math),
    FloatMath(Math),
    DoubleMath(Math),
    IntBits(Bits),
    LongBits(Bits),
    Negate,
    Increment(u16, i16),
    Convert(Conversion),
    LongCompare,
    /// The result when either side is not a number.
    FloatCompare(i8),
    DoubleCompare(i8),
    IfZero(Cond, u32),
    IfInts(Cond, u32),
    /// Whether the jump is taken when the references are the same.
    IfSame(bool, u32),
    IfNull(bool, u32),
    Goto(u32),
    Jsr(u32),
    Ret(u16),
    Switch(u32),
    Return,
    ReturnValue,
    GetStatic(u16),
    PutStatic(u16),
    GetField(u16),
    PutField(u16),
    InvokeVirtual(u16),
    InvokeSpecial(u16),
    InvokeStatic(u16),
    InvokeInterface(u16),
    New(u16),
    NewArray(Kind),
    NewObjectArray(u16),
    NewNestedArray(u16, u8),
    ArrayLength,
    Throw,
    CheckCast(u16),
    InstanceOf(u16),
    MonitorEnter,
    MonitorExit,
    /// An instruction of the format this interpreter does not run.
    Unsupported(u8),
}

#[derive(Debug)]
pub(crate) enum Jumps {
    Table { low: i32, targets: Vec<u32> },
    Lookup(Vec<(i32, u32)>),
}

#[derive(Debug)]
pub(crate) struct Switch {
    pub jumps: Jumps,
    pub default: u32,
}

/// An exception table row, in operation indexes; `catch` 0 takes everything.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Handler {
    pub start: u32,
    pub end: u32,
    pub target: u32,
    pub catch: u16,
}

#[derive(Debug)]
pub(crate) struct Code {
    pub max_stack: usize,
    pub max_locals: usize,
    pub ops: Vec<Op>,
    pub switches: Vec<Switch>,
    pub handlers: Vec<Handler>,
}

/// Where in the method a fault is, in operations.
pub(crate) type Located = (u32, CodeFault);

const UNSEEN: u32 = u32::MAX;

struct Decoder<'a> {
    reader: Reader<'a>,
    start: usize,
    locals: usize,
    switches: Vec<Switch>,
}

impl From<Ended> for CodeFault {
    fn from(_: Ended) -> Self {
        CodeFault::Truncated
    }
}

impl Code {
    /// Memory it holds.
    pub fn bytes(&self) -> usize {
        let jumps = |switch: &Switch| match &switch.jumps {
            Jumps::Table { targets, .. } => size_of_val(&**targets),
            Jumps::Lookup(pairs) => size_of_val(&**pairs),
        };
        size_of::<Code>()
            + self.ops.capacity() * size_of::<Op>()
            + size_of_val(&*self.handlers)
            + size_of_val(&*self.switches)
            + self.switches.iter().map(jumps).sum::<usize>()
    }

    pub fn decode(body: &Body) -> Result<Code, Located> {
        let size = body.code.len();
        let mut decoder = Decoder { reader: Reader::new(&body.code), start: 0, locals: usize::from(body.max_locals), switches: Vec::new() };
        let mut ops = Vec::new();
        // For each code byte, the operation that starts there.
        let mut index = vec![UNSEEN; size + 1];
        while decoder.reader.remaining() > 0 {
            decoder.start = decoder.reader.position();
            let at = ops.len() as u32;
            if let Some(slot) = index.get_mut(decoder.start) {
                *slot = at;
            }
            ops.push(decoder.next().map_err(|fault| (at, fault))?);
        }
        if let Some(slot) = index.last_mut() {
            *slot = ops.len() as u32;
        }
        let locate = |target: &mut u32, at: usize| -> Result<(), Located> {
            *target =
                index.get(*target as usize).copied().filter(|to| *to != UNSEEN && (*to as usize) < ops_len(&index)).ok_or((at as u32, CodeFault::BadTarget))?;
            Ok(())
        };
        for (at, op) in ops.iter_mut().enumerate() {
            match op {
                Op::IfZero(_, target) | Op::IfInts(_, target) | Op::IfSame(_, target) | Op::IfNull(_, target) | Op::Goto(target) | Op::Jsr(target) => {
                    locate(target, at)?
                }
                Op::Switch(which) => {
                    let Some(switch) = decoder.switches.get_mut(*which as usize) else { return Err((at as u32, CodeFault::BadTarget)) };
                    locate(&mut switch.default, at)?;
                    match &mut switch.jumps {
                        Jumps::Table { targets, .. } => targets.iter_mut().try_for_each(|target| locate(target, at))?,
                        Jumps::Lookup(pairs) => pairs.iter_mut().try_for_each(|(_, target)| locate(target, at))?,
                    }
                }
                _ => {}
            }
        }
        let mut handlers = Vec::with_capacity(body.handlers.len());
        for raw in &body.handlers {
            let find = |byte: u16| index.get(usize::from(byte)).copied().filter(|to| *to != UNSEEN).ok_or((0, CodeFault::BadTarget));
            let mut target = u32::from(raw.handler);
            locate(&mut target, 0)?;
            handlers.push(Handler { start: find(raw.start)?, end: find(raw.end)?, target, catch: raw.catch });
        }
        Ok(Code { max_stack: usize::from(body.max_stack), max_locals: usize::from(body.max_locals), ops, switches: decoder.switches, handlers })
    }
}

/// The number of operations, which the index keeps in its last slot.
fn ops_len(index: &[u32]) -> usize {
    index.last().copied().unwrap_or(0) as usize
}

impl Decoder<'_> {
    fn jump(&self, offset: i64) -> Result<u32, CodeFault> {
        u32::try_from(self.start as i64 + offset).map_err(|_| CodeFault::BadTarget)
    }

    fn near(&mut self) -> Result<u32, CodeFault> {
        let offset = self.reader.u16()? as i16;
        self.jump(i64::from(offset))
    }

    fn far(&mut self) -> Result<u32, CodeFault> {
        let offset = self.reader.u32()? as i32;
        self.jump(i64::from(offset))
    }

    fn local(&self, index: u16, wide: bool) -> Result<u16, CodeFault> {
        if usize::from(index) + usize::from(wide) < self.locals { Ok(index) } else { Err(CodeFault::BadLocal) }
    }

    fn short_local(&mut self, wide: bool) -> Result<u16, CodeFault> {
        let index = u16::from(self.reader.u8()?);
        self.local(index, wide)
    }

    fn next(&mut self) -> Result<Op, CodeFault> {
        let opcode = self.reader.u8()?;
        // The five typed forms of an instruction group: int, long, float,
        // double, reference.
        let wide = |group: u8| group == 1 || group == 3;
        let math = |row: u8| match row {
            0 => Math::Add,
            1 => Math::Sub,
            2 => Math::Mul,
            3 => Math::Div,
            _ => Math::Rem,
        };
        let element = |column: u8| match column {
            0 => Kind::Int,
            1 => Kind::Long,
            2 => Kind::Float,
            3 => Kind::Double,
            4 => Kind::Reference,
            5 => Kind::Byte,
            6 => Kind::Char,
            _ => Kind::Short,
        };
        let cond = |column: u8| match column {
            0 => Cond::Eq,
            1 => Cond::Ne,
            2 => Cond::Lt,
            3 => Cond::Ge,
            4 => Cond::Gt,
            _ => Cond::Le,
        };
        Ok(match opcode {
            0x00 => Op::Nop,
            0x01 => Op::Null,
            0x02..=0x08 => Op::Int(i32::from(opcode) - 3),
            0x09 | 0x0a => Op::Long(i32::from(opcode) - 9),
            0x0b..=0x0d => Op::Float(i32::from(opcode) - 11),
            0x0e | 0x0f => Op::Double(i32::from(opcode) - 14),
            0x10 => Op::Int(i32::from(self.reader.u8()? as i8)),
            0x11 => Op::Int(i32::from(self.reader.u16()? as i16)),
            0x12 => Op::Constant(u16::from(self.reader.u8()?)),
            0x13 | 0x14 => Op::Constant(self.reader.u16()?),
            0x15..=0x19 => Op::Load(self.short_local(wide(opcode - 0x15))?),
            0x1a..=0x2d => Op::Load(self.local(u16::from((opcode - 0x1a) % 4), wide((opcode - 0x1a) / 4))?),
            0x2e..=0x35 => Op::ArrayLoad(element(opcode - 0x2e)),
            0x36..=0x3a => Op::Store(self.short_local(wide(opcode - 0x36))?),
            0x3b..=0x4e => Op::Store(self.local(u16::from((opcode - 0x3b) % 4), wide((opcode - 0x3b) / 4))?),
            0x4f..=0x56 => Op::ArrayStore(element(opcode - 0x4f)),
            0x57 => Op::Pop,
            0x58 => Op::Pop2,
            0x59 => Op::Dup,
            0x5a => Op::DupX1,
            0x5b => Op::DupX2,
            0x5c => Op::Dup2,
            0x5d => Op::Dup2X1,
            0x5e => Op::Dup2X2,
            0x5f => Op::Swap,
            0x60..=0x73 => {
                let op = math((opcode - 0x60) / 4);
                match (opcode - 0x60) % 4 {
                    0 => Op::IntMath(op),
                    1 => Op::LongMath(op),
                    2 => Op::FloatMath(op),
                    _ => Op::DoubleMath(op),
                }
            }
            0x74..=0x77 => Op::Negate,
            0x78..=0x83 => {
                let op = match (opcode - 0x78) / 2 {
                    0 => Bits::Shl,
                    1 => Bits::Shr,
                    2 => Bits::Ushr,
                    3 => Bits::And,
                    4 => Bits::Or,
                    _ => Bits::Xor,
                };
                if opcode % 2 == 0 { Op::IntBits(op) } else { Op::LongBits(op) }
            }
            0x84 => Op::Increment(self.short_local(false)?, i16::from(self.reader.u8()? as i8)),
            0x85 => Op::Convert(Conversion::I2L),
            0x86 => Op::Convert(Conversion::I2F),
            0x87 => Op::Convert(Conversion::I2D),
            0x88 => Op::Convert(Conversion::L2I),
            0x89 => Op::Convert(Conversion::L2F),
            0x8a => Op::Convert(Conversion::L2D),
            0x8b => Op::Convert(Conversion::F2I),
            0x8c => Op::Convert(Conversion::F2L),
            0x8d => Op::Convert(Conversion::F2D),
            0x8e => Op::Convert(Conversion::D2I),
            0x8f => Op::Convert(Conversion::D2L),
            0x90 => Op::Convert(Conversion::D2F),
            0x91 => Op::Convert(Conversion::I2B),
            0x92 => Op::Convert(Conversion::I2C),
            0x93 => Op::Convert(Conversion::I2S),
            0x94 => Op::LongCompare,
            0x95 => Op::FloatCompare(-1),
            0x96 => Op::FloatCompare(1),
            0x97 => Op::DoubleCompare(-1),
            0x98 => Op::DoubleCompare(1),
            0x99..=0x9e => Op::IfZero(cond(opcode - 0x99), self.near()?),
            0x9f..=0xa4 => Op::IfInts(cond(opcode - 0x9f), self.near()?),
            0xa5 => Op::IfSame(true, self.near()?),
            0xa6 => Op::IfSame(false, self.near()?),
            0xa7 => Op::Goto(self.near()?),
            0xa8 => Op::Jsr(self.near()?),
            0xa9 => Op::Ret(self.short_local(false)?),
            0xaa | 0xab => self.switch(opcode == 0xaa)?,
            0xac..=0xb0 => Op::ReturnValue,
            0xb1 => Op::Return,
            0xb2 => Op::GetStatic(self.reader.u16()?),
            0xb3 => Op::PutStatic(self.reader.u16()?),
            0xb4 => Op::GetField(self.reader.u16()?),
            0xb5 => Op::PutField(self.reader.u16()?),
            0xb6 => Op::InvokeVirtual(self.reader.u16()?),
            0xb7 => Op::InvokeSpecial(self.reader.u16()?),
            0xb8 => Op::InvokeStatic(self.reader.u16()?),
            0xb9 => {
                let index = self.reader.u16()?;
                self.reader.skip(2)?;
                Op::InvokeInterface(index)
            }
            0xba => {
                self.reader.skip(4)?;
                Op::Unsupported(opcode)
            }
            0xbb => Op::New(self.reader.u16()?),
            0xbc => Op::NewArray(match self.reader.u8()? {
                4 => Kind::Boolean,
                5 => Kind::Char,
                6 => Kind::Float,
                7 => Kind::Double,
                8 => Kind::Byte,
                9 => Kind::Short,
                10 => Kind::Int,
                11 => Kind::Long,
                _ => return Err(CodeFault::BadConstant),
            }),
            0xbd => Op::NewObjectArray(self.reader.u16()?),
            0xbe => Op::ArrayLength,
            0xbf => Op::Throw,
            0xc0 => Op::CheckCast(self.reader.u16()?),
            0xc1 => Op::InstanceOf(self.reader.u16()?),
            0xc2 => Op::MonitorEnter,
            0xc3 => Op::MonitorExit,
            0xc4 => {
                let inner = self.reader.u8()?;
                let index = self.reader.u16()?;
                match inner {
                    0x15..=0x19 => Op::Load(self.local(index, wide(inner - 0x15))?),
                    0x36..=0x3a => Op::Store(self.local(index, wide(inner - 0x36))?),
                    0x84 => Op::Increment(self.local(index, false)?, self.reader.u16()? as i16),
                    0xa9 => Op::Ret(self.local(index, false)?),
                    _ => return Err(CodeFault::BadOpcode),
                }
            }
            0xc5 => Op::NewNestedArray(self.reader.u16()?, self.reader.u8()?),
            0xc6 => Op::IfNull(true, self.near()?),
            0xc7 => Op::IfNull(false, self.near()?),
            0xc8 => Op::Goto(self.far()?),
            0xc9 => Op::Jsr(self.far()?),
            0xca..=0xff => return Err(CodeFault::BadOpcode),
        })
    }

    fn switch(&mut self, table: bool) -> Result<Op, CodeFault> {
        while self.reader.position() % 4 != 0 {
            self.reader.skip(1)?;
        }
        let default = self.far()?;
        let jumps = if table {
            let (low, high) = (self.reader.u32()? as i32, self.reader.u32()? as i32);
            let mut targets = Vec::new();
            for _ in low..=high {
                targets.push(self.far()?);
            }
            Jumps::Table { low, targets }
        } else {
            let mut pairs = Vec::new();
            for _ in 0..self.reader.u32()? {
                pairs.push((self.reader.u32()? as i32, self.far()?));
            }
            Jumps::Lookup(pairs)
        };
        self.switches.push(Switch { jumps, default });
        Ok(Op::Switch(self.switches.len() as u32 - 1))
    }
}
