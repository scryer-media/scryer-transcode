//! The instruction loop.
//!
//! Operand types and stack depth are checked on every access: a method that
//! breaks them ends the run with [`BdjError::MalformedCode`], never a panic.

use super::class::{Call, ClassId, Link, Origin, Target, default_value};
use super::flow::{Exc, Flow, Outcome, Then, raise};
use super::heap::Payload;
use super::thread::{Frame, State, Thread};
use super::value::{NULL, Ref, Value};
use super::{INSTRUCTION_NS, MAX_NATIVE_DEPTH, Monitor, Vm};
use crate::classfile::{ACC_STATIC, ACC_SYNCHRONIZED, Constant, Kind};
use crate::code::{Bits, Code, Cond, Conversion, Jumps, Math, Op};
use crate::error::{BdjError, CodeFault};
use crate::limits::LimitKind;
use std::rc::Rc;

/// Where the loop goes after an instruction.
enum Step {
    Next,
    Jump(u32),
    /// The top frame is another one now.
    Frame,
    /// The outermost frame of this run returned.
    Done(Value),
}

/// Why the loop stopped.
pub(super) enum Exit {
    Returned(Value),
    /// No frame took the exception.
    Threw(Ref),
    /// The thread used its share or gave up the processor.
    Paused,
}

type StepResult = Outcome<Step>;

impl Vm {
    // ----- operand stack -----

    fn push(&mut self, value: Value) -> Result<(), CodeFault> {
        if self.current.values.len() >= self.high {
            return Err(CodeFault::StackOverflow);
        }
        self.current.values.push(value);
        Ok(())
    }

    fn pop(&mut self) -> Result<Value, CodeFault> {
        if self.current.values.len() <= self.low {
            return Err(CodeFault::StackUnderflow);
        }
        self.current.values.pop().ok_or(CodeFault::StackUnderflow)
    }

    fn pop_int(&mut self) -> Result<i32, CodeFault> {
        if let Value::Int(value) = self.pop()? { Ok(value) } else { Err(CodeFault::TypeMismatch) }
    }

    fn pop_long(&mut self) -> Result<i64, CodeFault> {
        if let Value::Long(value) = self.pop()? { Ok(value) } else { Err(CodeFault::TypeMismatch) }
    }

    fn pop_float(&mut self) -> Result<f32, CodeFault> {
        if let Value::Float(value) = self.pop()? { Ok(value) } else { Err(CodeFault::TypeMismatch) }
    }

    fn pop_double(&mut self) -> Result<f64, CodeFault> {
        if let Value::Double(value) = self.pop()? { Ok(value) } else { Err(CodeFault::TypeMismatch) }
    }

    fn pop_ref(&mut self) -> Result<Ref, CodeFault> {
        if let Value::Ref(value) = self.pop()? { Ok(value) } else { Err(CodeFault::TypeMismatch) }
    }

    /// Pops one wide value or two narrow ones, in stack order.
    fn pop_pair(&mut self) -> Result<Pair, CodeFault> {
        let top = self.pop()?;
        Ok(if top.is_wide() { Pair::One(top) } else { Pair::Two(self.pop()?, top) })
    }

    fn push_pair(&mut self, pair: Pair) -> Result<(), CodeFault> {
        match pair {
            Pair::One(value) => self.push(value),
            Pair::Two(first, second) => {
                self.push(first)?;
                self.push(second)
            }
        }
    }

    // ----- frames -----

    /// Starts a disc method above the current frame.
    pub fn push_frame(&mut self, class: ClassId, method: u32, arguments: &[Value], then: Then) -> Outcome<()> {
        if self.current.frames.len() >= self.limits.call_depth {
            return Err(LimitKind::CallDepth.into());
        }
        let code = self.code(class, method)?;
        let access = match &self.class(class).origin {
            Origin::Disc(disc) => disc.file.methods.get(method as usize).map(|method| method.access).unwrap_or(0),
            Origin::Platform(_) | Origin::Unknown | Origin::Array(_) | Origin::Primitive => 0,
        };
        let mut lock = Ref::NULL;
        if access & ACC_SYNCHRONIZED != 0 {
            lock = if access & ACC_STATIC != 0 {
                self.mirror(class)?
            } else {
                arguments.first().map(|value| if let Value::Ref(r) = value { *r } else { Ref::NULL }).unwrap_or_default()
            };
            // When the lock is held elsewhere the caller runs its call again
            // once it is free.
            self.enter(lock)?;
        }
        // The stack grows by whole frames, counted before they take memory.
        let needed = self.current.values.len() + arguments.len() * 2 + code.max_locals + code.max_stack;
        let room = self.current.values.capacity();
        if needed > room {
            let room_then = needed.max(room.saturating_mul(2));
            self.grow((room_then - room) * size_of::<Value>())?;
            self.current.values.reserve_exact(room_then - self.current.values.len());
        }
        let frames = self.current.frames.capacity();
        if self.current.frames.len() == frames {
            let more = frames.max(4);
            self.grow(more * size_of::<Frame>())?;
            self.current.frames.reserve_exact(more);
        }
        let values = &mut self.current.values;
        let locals = values.len();
        for argument in arguments {
            values.push(*argument);
            if argument.is_wide() {
                values.push(Value::Nothing);
            }
        }
        if values.len() - locals > code.max_locals {
            values.truncate(locals);
            return Err(CodeFault::BadLocal.into());
        }
        values.resize(locals + code.max_locals, Value::Nothing);
        let stack = values.len();
        self.current.frames.push(Frame { class, method, code, pc: 0, locals, stack, lock, then });
        Ok(())
    }

    fn set_pc(&mut self, pc: usize) {
        if let Some(frame) = self.current.frames.last_mut() {
            frame.pc = pc;
        }
    }

    /// Ends the top frame and hands its result on.
    fn finish_frame(&mut self, result: Value, floor: usize) -> StepResult {
        let Some(frame) = self.current.frames.pop() else { return Ok(Step::Done(result)) };
        self.current.values.truncate(frame.locals);
        if !frame.lock.is_null() {
            self.exit(frame.lock)?;
        }
        let result = match frame.then {
            Then::Push => result,
            Then::Give(value) => value,
            Then::Initialized(class) => {
                self.class_mut(class).init = super::class::InitState::Ready;
                // The caller's instruction runs again.
                return Ok(if self.current.frames.len() <= floor { Step::Done(Value::Nothing) } else { Step::Frame });
            }
        };
        if self.current.frames.len() <= floor {
            return Ok(Step::Done(result));
        }
        self.load_bounds();
        if let Some(caller) = self.current.frames.last_mut() {
            caller.pc += 1;
        }
        if result != Value::Nothing {
            self.push(result)?;
        }
        Ok(Step::Frame)
    }

    fn load_bounds(&mut self) {
        if let Some(frame) = self.current.frames.last() {
            self.low = frame.stack;
            self.high = frame.stack + frame.code.max_stack;
        }
    }

    // ----- monitors -----

    /// Takes a monitor, or parks the thread until it is free.
    pub(super) fn enter(&mut self, object: Ref) -> Outcome<()> {
        if object.is_null() {
            return raise(Exc::NullPointer, "monitor");
        }
        let me = self.current.id;
        match self.monitors.get_mut(&object) {
            None => {
                self.monitors.insert(object, Monitor { owner: me, count: 1 });
                Ok(())
            }
            Some(monitor) if monitor.owner == me => {
                monitor.count = monitor.count.saturating_add(1);
                Ok(())
            }
            Some(_) if self.nested > 0 => raise(Exc::IllegalMonitor, "a lock held by another thread inside a platform callback"),
            Some(_) => {
                self.current.state = State::Entering(object);
                Err(Flow::Park)
            }
        }
    }

    pub(super) fn exit(&mut self, object: Ref) -> Outcome<()> {
        let me = self.current.id;
        match self.monitors.get_mut(&object) {
            Some(monitor) if monitor.owner == me => {
                monitor.count -= 1;
                if monitor.count == 0 {
                    self.monitors.remove(&object);
                }
                Ok(())
            }
            _ => raise(Exc::IllegalMonitor, "not the owner"),
        }
    }

    // ----- the loop -----

    /// Runs nested frames to their end.
    pub(super) fn run_nested(&mut self, floor: usize) -> Outcome {
        match self.execute(floor, u64::MAX)? {
            Exit::Returned(value) => Ok(value),
            Exit::Threw(exception) => Err(Flow::Throw(exception)),
            // Without a budget and with blocking calls refused, a nested run
            // does not pause.
            Exit::Paused => raise(Exc::IllegalState, "a platform callback tried to wait"),
        }
    }

    /// Runs the current thread until its frames are back at `floor`, it used
    /// `budget` instructions, it gave up the processor, or the heap wants a
    /// collection, which only happens between turns.
    pub(super) fn execute(&mut self, floor: usize, budget: u64) -> Result<Exit, BdjError> {
        let end = self.instructions.saturating_add(budget);
        'frame: loop {
            let Some(frame) = self.current.frames.last() else { return Ok(Exit::Returned(Value::Nothing)) };
            let (code, class, locals) = (frame.code.clone(), frame.class, frame.locals);
            let mut pc = frame.pc;
            self.load_bounds();
            loop {
                if self.instructions >= end || (self.nested == 0 && self.heap.wants_collection()) {
                    self.set_pc(pc);
                    return Ok(Exit::Paused);
                }
                self.instructions += 1;
                if self.nested > 0 && self.instructions > self.limits.instructions {
                    return Err(BdjError::Limit { which: LimitKind::Instructions });
                }
                let step = match code.ops.get(pc) {
                    Some(op) => self.step(*op, &code, class, locals, pc, floor),
                    None => Err(CodeFault::Truncated.into()),
                };
                let flow = match step {
                    Ok(Step::Next) => {
                        pc += 1;
                        continue;
                    }
                    Ok(Step::Jump(target)) => {
                        pc = target as usize;
                        continue;
                    }
                    Ok(Step::Frame) => continue 'frame,
                    Ok(Step::Done(value)) => return Ok(Exit::Returned(value)),
                    Err(flow) => flow,
                };
                let exception = match flow {
                    Flow::Throw(exception) => exception,
                    Flow::Raise(kind, message) => match self.throwable(kind, &message) {
                        Ok(exception) => exception,
                        Err(flow) => return Err(self.fail(flow)),
                    },
                    Flow::Retry => continue 'frame,
                    Flow::Park if self.nested == 0 => return Ok(Exit::Paused),
                    Flow::Block if self.nested == 0 => {
                        self.set_pc(pc + 1);
                        return Ok(Exit::Paused);
                    }
                    // A callback cannot wait; the call ends at once instead.
                    Flow::Park | Flow::Block => {
                        self.current.state = State::Runnable;
                        pc += 1;
                        continue;
                    }
                    other => return Err(self.fail(other)),
                };
                // `finish_frame` may already have dropped the frame, so the
                // frame's own place is only used while it is on top.
                if self.current.frames.last().is_some_and(|frame| Rc::ptr_eq(&frame.code, &code) && frame.locals == locals) {
                    self.set_pc(pc);
                }
                if let Some(exception) = self.unwind(exception, floor)? {
                    return Ok(Exit::Threw(exception));
                }
                continue 'frame;
            }
        }
    }

    /// Turns what ended the loop into the error that ends the run.
    pub fn fail(&self, flow: Flow) -> BdjError {
        match flow {
            Flow::Fail(error) => *error,
            Flow::Fault(fault) => {
                let (class, method, instruction) = self.location();
                BdjError::MalformedCode { class, method, instruction, fault }
            }
            Flow::Throw(_) | Flow::Raise(..) | Flow::Block | Flow::Park | Flow::Retry | Flow::Invoke(_) => {
                let (class, method, instruction) = self.location();
                BdjError::MalformedCode { class, method, instruction, fault: CodeFault::TypeMismatch }
            }
        }
    }

    fn location(&self) -> (String, String, u32) {
        let Some(frame) = self.current.frames.last() else { return Default::default() };
        let class = self.class(frame.class);
        let method = match &class.origin {
            Origin::Disc(disc) => {
                disc.file.methods.get(frame.method as usize).map(|method| format!("{}{}", method.name, method.descriptor)).unwrap_or_default()
            }
            Origin::Platform(_) | Origin::Unknown | Origin::Array(_) | Origin::Primitive => String::new(),
        };
        (class.text.to_string(), method, frame.pc as u32)
    }

    /// What a thread is doing: its state, and its methods, innermost first.
    pub fn describe(&self, thread: &Thread) -> String {
        let mut text = format!("app {} {:?} {:?}", thread.app.0, thread.role, thread.state);
        for frame in thread.frames.iter().rev().take(24) {
            let class = self.class(frame.class);
            let method = match &class.origin {
                Origin::Disc(disc) => disc.file.methods.get(frame.method as usize).map(|method| method.name.to_string()).unwrap_or_default(),
                Origin::Platform(_) | Origin::Unknown | Origin::Array(_) | Origin::Primitive => String::new(),
            };
            text.push_str(&format!("\n  {}.{method}@{}", class.text, frame.pc));
        }
        text
    }

    /// Finds the handler of an exception above `floor`. Returns the exception
    /// when no frame takes it.
    pub(super) fn unwind(&mut self, mut exception: Ref, floor: usize) -> Result<Option<Ref>, BdjError> {
        while self.current.frames.len() > floor {
            let Some(frame) = self.current.frames.last() else { break };
            let (class, pc, code, stack) = (frame.class, frame.pc as u32, frame.code.clone(), frame.stack);
            for handler in &code.handlers {
                if pc < handler.start || pc >= handler.end || !self.catches(class, handler.catch, exception)? {
                    continue;
                }
                self.current.values.truncate(stack);
                self.load_bounds();
                if let Err(fault) = self.push(Value::Ref(exception)) {
                    return Err(self.fail(fault.into()));
                }
                self.set_pc(handler.target as usize);
                return Ok(None);
            }
            let Some(frame) = self.current.frames.pop() else { break };
            self.current.values.truncate(frame.locals);
            if !frame.lock.is_null() {
                // The frame owned the monitor unless its code gave it away.
                let _ = self.exit(frame.lock);
            }
            if let Then::Initialized(class) = frame.then {
                self.class_mut(class).init = super::class::InitState::Failed;
                if !self.is_instance(exception, "java/lang/Error") {
                    let message = self.class_text(exception).to_string();
                    let cause = exception;
                    exception = self.throwable(Exc::InitializerError, &message).map_err(|flow| self.fail(flow))?;
                    if let Ok(Payload::Throwable { cause: place, .. }) = self.payload_mut(exception) {
                        *place = cause;
                    }
                }
            }
        }
        Ok(Some(exception))
    }

    fn catches(&mut self, class: ClassId, catch: u16, exception: Ref) -> Result<bool, BdjError> {
        if catch == 0 {
            return Ok(true);
        }
        let wanted = match self.resolve_class(class, catch) {
            Ok(wanted) => self.class(wanted).name,
            // A handler for a class that does not exist takes nothing.
            Err(Flow::Raise(..) | Flow::Throw(_)) => return Ok(false),
            Err(flow) => return Err(self.fail(flow)),
        };
        Ok(self.heap.get(exception).is_some_and(|object| self.is_subclass(object.class, wanted)))
    }

    // ----- instructions -----

    fn step(&mut self, op: Op, code: &Rc<Code>, class: ClassId, locals: usize, pc: usize, floor: usize) -> StepResult {
        match op {
            Op::Nop => {}
            Op::Null => self.push(NULL)?,
            Op::Int(value) => self.push(Value::Int(value))?,
            Op::Long(value) => self.push(Value::Long(i64::from(value)))?,
            Op::Float(value) => self.push(Value::Float(value as f32))?,
            Op::Double(value) => self.push(Value::Double(f64::from(value)))?,
            Op::Constant(index) => {
                let value = self.constant(class, index)?;
                self.push(value)?;
            }
            Op::Load(index) => {
                let value = self.current.values.get(locals + usize::from(index)).copied().ok_or(CodeFault::BadLocal)?;
                if value == Value::Nothing {
                    return Err(CodeFault::TypeMismatch.into());
                }
                self.push(value)?;
            }
            Op::Store(index) => {
                let value = self.pop()?;
                *self.current.values.get_mut(locals + usize::from(index)).ok_or(CodeFault::BadLocal)? = value;
            }
            Op::ArrayLoad(kind) => {
                let index = self.pop_int()?;
                let array = self.pop_ref()?;
                let value = self.array_load(array, index, kind)?;
                self.push(value)?;
            }
            Op::ArrayStore(kind) => {
                let value = self.pop()?;
                let index = self.pop_int()?;
                let array = self.pop_ref()?;
                self.array_store(array, index, kind, value)?;
            }
            Op::Pop => {
                self.pop()?;
            }
            Op::Pop2 => {
                self.pop_pair()?;
            }
            Op::Dup => {
                let top = self.pop()?;
                self.push(top)?;
                self.push(top)?;
            }
            Op::DupX1 => {
                let (top, under) = (self.pop()?, self.pop()?);
                self.push(top)?;
                self.push(under)?;
                self.push(top)?;
            }
            Op::DupX2 => {
                let top = self.pop()?;
                let under = self.pop_pair()?;
                self.push(top)?;
                self.push_pair(under)?;
                self.push(top)?;
            }
            Op::Dup2 => {
                let top = self.pop_pair()?;
                self.push_pair(top)?;
                self.push_pair(top)?;
            }
            Op::Dup2X1 => {
                let top = self.pop_pair()?;
                let under = self.pop()?;
                self.push_pair(top)?;
                self.push(under)?;
                self.push_pair(top)?;
            }
            Op::Dup2X2 => {
                let top = self.pop_pair()?;
                let under = self.pop_pair()?;
                self.push_pair(top)?;
                self.push_pair(under)?;
                self.push_pair(top)?;
            }
            Op::Swap => {
                let (top, under) = (self.pop()?, self.pop()?);
                self.push(top)?;
                self.push(under)?;
            }
            Op::IntMath(math) => {
                let (right, left) = (self.pop_int()?, self.pop_int()?);
                self.push(Value::Int(match math {
                    Math::Add => left.wrapping_add(right),
                    Math::Sub => left.wrapping_sub(right),
                    Math::Mul => left.wrapping_mul(right),
                    Math::Div | Math::Rem if right == 0 => return raise(Exc::Arithmetic, "/ by zero"),
                    Math::Div => left.wrapping_div(right),
                    Math::Rem => left.wrapping_rem(right),
                }))?;
            }
            Op::LongMath(math) => {
                let (right, left) = (self.pop_long()?, self.pop_long()?);
                self.push(Value::Long(match math {
                    Math::Add => left.wrapping_add(right),
                    Math::Sub => left.wrapping_sub(right),
                    Math::Mul => left.wrapping_mul(right),
                    Math::Div | Math::Rem if right == 0 => return raise(Exc::Arithmetic, "/ by zero"),
                    Math::Div => left.wrapping_div(right),
                    Math::Rem => left.wrapping_rem(right),
                }))?;
            }
            Op::FloatMath(math) => {
                let (right, left) = (self.pop_float()?, self.pop_float()?);
                self.push(Value::Float(match math {
                    Math::Add => left + right,
                    Math::Sub => left - right,
                    Math::Mul => left * right,
                    Math::Div => left / right,
                    Math::Rem => left % right,
                }))?;
            }
            Op::DoubleMath(math) => {
                let (right, left) = (self.pop_double()?, self.pop_double()?);
                self.push(Value::Double(match math {
                    Math::Add => left + right,
                    Math::Sub => left - right,
                    Math::Mul => left * right,
                    Math::Div => left / right,
                    Math::Rem => left % right,
                }))?;
            }
            Op::IntBits(bits) => {
                let (right, left) = (self.pop_int()?, self.pop_int()?);
                self.push(Value::Int(match bits {
                    Bits::Shl => left.wrapping_shl(right as u32),
                    Bits::Shr => left.wrapping_shr(right as u32),
                    Bits::Ushr => (left as u32).wrapping_shr(right as u32) as i32,
                    Bits::And => left & right,
                    Bits::Or => left | right,
                    Bits::Xor => left ^ right,
                }))?;
            }
            Op::LongBits(bits) => {
                let right = match bits {
                    Bits::Shl | Bits::Shr | Bits::Ushr => i64::from(self.pop_int()?),
                    Bits::And | Bits::Or | Bits::Xor => self.pop_long()?,
                };
                let left = self.pop_long()?;
                self.push(Value::Long(match bits {
                    Bits::Shl => left.wrapping_shl(right as u32),
                    Bits::Shr => left.wrapping_shr(right as u32),
                    Bits::Ushr => (left as u64).wrapping_shr(right as u32) as i64,
                    Bits::And => left & right,
                    Bits::Or => left | right,
                    Bits::Xor => left ^ right,
                }))?;
            }
            Op::Negate => {
                let value = match self.pop()? {
                    Value::Int(value) => Value::Int(value.wrapping_neg()),
                    Value::Long(value) => Value::Long(value.wrapping_neg()),
                    Value::Float(value) => Value::Float(-value),
                    Value::Double(value) => Value::Double(-value),
                    Value::Nothing | Value::Ref(_) | Value::ReturnTo(_) => return Err(CodeFault::TypeMismatch.into()),
                };
                self.push(value)?;
            }
            Op::Increment(index, amount) => match self.current.values.get_mut(locals + usize::from(index)) {
                Some(Value::Int(value)) => *value = value.wrapping_add(i32::from(amount)),
                _ => return Err(CodeFault::TypeMismatch.into()),
            },
            Op::Convert(conversion) => {
                let value = self.convert(conversion)?;
                self.push(value)?;
            }
            Op::LongCompare => {
                let (right, left) = (self.pop_long()?, self.pop_long()?);
                self.push(Value::Int(left.cmp(&right) as i32))?;
            }
            Op::FloatCompare(unordered) => {
                let (right, left) = (self.pop_float()?, self.pop_float()?);
                self.push(Value::Int(left.partial_cmp(&right).map_or(i32::from(unordered), |order| order as i32)))?;
            }
            Op::DoubleCompare(unordered) => {
                let (right, left) = (self.pop_double()?, self.pop_double()?);
                self.push(Value::Int(left.partial_cmp(&right).map_or(i32::from(unordered), |order| order as i32)))?;
            }
            Op::IfZero(cond, target) => {
                if holds(cond, self.pop_int()?, 0) {
                    return Ok(Step::Jump(target));
                }
            }
            Op::IfInts(cond, target) => {
                let (right, left) = (self.pop_int()?, self.pop_int()?);
                if holds(cond, left, right) {
                    return Ok(Step::Jump(target));
                }
            }
            Op::IfSame(same, target) => {
                if (self.pop_ref()? == self.pop_ref()?) == same {
                    return Ok(Step::Jump(target));
                }
            }
            Op::IfNull(null, target) => {
                if self.pop_ref()?.is_null() == null {
                    return Ok(Step::Jump(target));
                }
            }
            Op::Goto(target) => return Ok(Step::Jump(target)),
            Op::Jsr(target) => {
                self.push(Value::ReturnTo(pc as u32 + 1))?;
                return Ok(Step::Jump(target));
            }
            Op::Ret(index) => match self.current.values.get(locals + usize::from(index)) {
                Some(Value::ReturnTo(target)) => return Ok(Step::Jump(*target)),
                _ => return Err(CodeFault::TypeMismatch.into()),
            },
            Op::Switch(which) => {
                let key = self.pop_int()?;
                let switch = code.switches.get(which as usize).ok_or(CodeFault::BadTarget)?;
                let target = match &switch.jumps {
                    Jumps::Table { low, targets } => usize::try_from(i64::from(key) - i64::from(*low)).ok().and_then(|index| targets.get(index)).copied(),
                    Jumps::Lookup(pairs) => pairs.iter().find(|(case, _)| *case == key).map(|(_, target)| *target),
                };
                return Ok(Step::Jump(target.unwrap_or(switch.default)));
            }
            Op::Return => return self.finish_frame(Value::Nothing, floor),
            Op::ReturnValue => {
                let value = self.pop()?;
                return self.finish_frame(value, floor);
            }
            Op::GetStatic(index) => {
                self.set_pc(pc);
                let value = match self.resolve_field(class, index, true)? {
                    Link::Static(owner, slot) => {
                        self.initialize(owner)?;
                        self.class(owner).statics.get(slot as usize).map(|(_, value)| *value).unwrap_or(NULL)
                    }
                    Link::MissingField(kind) => default_value(kind),
                    Link::Open | Link::Text(_) | Link::Class(_) | Link::Field(_) | Link::Call(_) => return Err(CodeFault::BadConstant.into()),
                };
                self.push(value)?;
            }
            Op::PutStatic(index) => {
                self.set_pc(pc);
                let link = self.resolve_field(class, index, true)?;
                if let Link::Static(owner, _) = link {
                    self.initialize(owner)?;
                }
                let value = self.pop()?;
                if let Link::Static(owner, slot) = link
                    && let Some((_, place)) = self.class_mut(owner).statics.get_mut(slot as usize)
                {
                    *place = value;
                }
            }
            Op::GetField(index) => {
                let link = self.resolve_field(class, index, false)?;
                let object = self.pop_ref()?;
                let object = self.object(object)?;
                let value = match link {
                    Link::Field(slot) => object.fields.get(slot as usize).copied().ok_or(CodeFault::TypeMismatch)?,
                    Link::MissingField(kind) => default_value(kind),
                    Link::Open | Link::Text(_) | Link::Class(_) | Link::Static(..) | Link::Call(_) => return Err(CodeFault::BadConstant.into()),
                };
                self.push(value)?;
            }
            Op::PutField(index) => {
                let link = self.resolve_field(class, index, false)?;
                let value = self.pop()?;
                let object = self.pop_ref()?;
                let object = self.object_mut(object)?;
                match link {
                    Link::Field(slot) => *object.fields.get_mut(slot as usize).ok_or(CodeFault::TypeMismatch)? = value,
                    Link::MissingField(_) => {}
                    Link::Open | Link::Text(_) | Link::Class(_) | Link::Static(..) | Link::Call(_) => return Err(CodeFault::BadConstant.into()),
                }
            }
            Op::InvokeVirtual(index) | Op::InvokeInterface(index) => {
                self.set_pc(pc);
                let call = self.resolve_call(class, index)?;
                let base = self.arguments_base(call.arguments + 1)?;
                let receiver = self.receiver(base)?;
                let object = self.heap.get(receiver).ok_or_else(|| Flow::Raise(Exc::NullPointer, self.names.text(call.name).to_string()))?;
                let target = self.find_method(object.class, call.name, call.descriptor)?;
                return self.invoke(target, base, &call);
            }
            Op::InvokeSpecial(index) => {
                self.set_pc(pc);
                let call = self.resolve_call(class, index)?;
                let base = self.arguments_base(call.arguments + 1)?;
                if self.receiver(base)?.is_null() {
                    return raise(Exc::NullPointer, "");
                }
                let target = self.find_method(call.owner, call.name, call.descriptor)?;
                return self.invoke(target, base, &call);
            }
            Op::InvokeStatic(index) => {
                self.set_pc(pc);
                let call = self.resolve_call(class, index)?;
                let base = self.arguments_base(call.arguments)?;
                let target = self.find_method(call.owner, call.name, call.descriptor)?;
                if let Target::Java { class, .. } = target {
                    self.initialize(class)?;
                }
                return self.invoke(target, base, &call);
            }
            Op::New(index) => {
                self.set_pc(pc);
                let wanted = self.resolve_class(class, index)?;
                if self.class(wanted).is_abstract {
                    return raise(Exc::InstantiationError, self.class(wanted).text.to_string());
                }
                self.initialize(wanted)?;
                let object = self.instantiate(wanted)?;
                self.push(Value::Ref(object))?;
            }
            Op::NewArray(kind) => {
                let length = self.pop_int()?;
                let array = self.new_array(kind, length)?;
                self.push(Value::Ref(array))?;
            }
            Op::NewObjectArray(index) => {
                let element = self.resolve_class(class, index)?;
                let length = self.pop_int()?;
                let array = self.new_object_array(element, length)?;
                self.push(Value::Ref(array))?;
            }
            Op::NewNestedArray(index, dimensions) => {
                let array = self.resolve_class(class, index)?;
                let mut lengths = Vec::with_capacity(usize::from(dimensions));
                for _ in 0..dimensions {
                    lengths.push(self.pop_int()?);
                }
                lengths.reverse();
                let array = self.nested_array(array, &lengths)?;
                self.push(Value::Ref(array))?;
            }
            Op::ArrayLength => {
                let array = self.pop_ref()?;
                let length = self.payload(array)?.array_length().ok_or(CodeFault::TypeMismatch)?;
                self.push(Value::Int(length as i32))?;
            }
            Op::Throw => {
                let exception = self.pop_ref()?;
                if exception.is_null() {
                    return raise(Exc::NullPointer, "throw null");
                }
                return Err(Flow::Throw(exception));
            }
            Op::CheckCast(index) => {
                let wanted = self.resolve_class(class, index)?;
                let object = self.pop_ref()?;
                if let Some(held) = self.heap.get(object)
                    && !self.is_subclass(held.class, self.class(wanted).name)
                {
                    return raise(Exc::ClassCast, format!("{} is not {}", self.class(held.class).text, self.class(wanted).text));
                }
                self.push(Value::Ref(object))?;
            }
            Op::InstanceOf(index) => {
                let wanted = self.resolve_class(class, index)?;
                let object = self.pop_ref()?;
                let is = self.heap.get(object).is_some_and(|held| self.is_subclass(held.class, self.class(wanted).name));
                self.push(Value::of(is))?;
            }
            Op::MonitorEnter => {
                self.set_pc(pc);
                let base = self.arguments_base(1)?;
                let object = self.receiver(base)?;
                self.enter(object)?;
                self.pop()?;
            }
            Op::MonitorExit => {
                let object = self.pop_ref()?;
                self.exit(object)?;
            }
            Op::Unsupported(opcode) => {
                let (class, method, _) = self.location();
                return Err(BdjError::UnsupportedInstruction { class, method, opcode }.into());
            }
        }
        Ok(Step::Next)
    }

    /// Where the arguments of a call start on the operand stack. They stay
    /// there until the call is done, so a call that must wait can run again.
    fn arguments_base(&self, count: usize) -> Result<usize, CodeFault> {
        self.current.values.len().checked_sub(count).filter(|base| *base >= self.low).ok_or(CodeFault::StackUnderflow)
    }

    fn receiver(&self, base: usize) -> Result<Ref, CodeFault> {
        if let Some(Value::Ref(r)) = self.current.values.get(base) { Ok(*r) } else { Err(CodeFault::TypeMismatch) }
    }

    fn invoke(&mut self, target: Target, base: usize, call: &Call) -> StepResult {
        let arguments: Vec<Value> = self.current.values.get(base..).unwrap_or_default().to_vec();
        self.invoke_with(target, arguments, Then::Push, base, call.result.is_some())
    }

    fn invoke_with(&mut self, mut target: Target, mut arguments: Vec<Value>, mut then: Then, base: usize, has_result: bool) -> StepResult {
        for _ in 0..MAX_NATIVE_DEPTH {
            match self.invoke_one(target, arguments, then, base, has_result) {
                // A platform method that hands over to another one.
                Err(Flow::Invoke(next)) => (target, arguments, then) = (next.target, next.arguments, next.then),
                result => return result,
            }
        }
        Err(LimitKind::CallDepth.into())
    }

    fn invoke_one(&mut self, target: Target, arguments: Vec<Value>, then: Then, base: usize, has_result: bool) -> StepResult {
        if let Target::Java { class, method } = target {
            self.push_frame(class, method, &arguments, then)?;
            // The arguments were copied above the caller's operand stack;
            // move the new frame down over them.
            if let Some(frame) = self.current.frames.last_mut() {
                let shift = frame.locals.saturating_sub(base);
                frame.locals -= shift;
                frame.stack -= shift;
                self.current.values.drain(base..base + shift);
            }
            return Ok(Step::Frame);
        }
        let result = match self.run_target(target, &arguments) {
            Ok(result) => result,
            Err(flow @ (Flow::Invoke(_) | Flow::Park | Flow::Retry | Flow::Fail(_) | Flow::Fault(_))) => return Err(flow),
            Err(flow @ (Flow::Throw(_) | Flow::Raise(..) | Flow::Block)) => {
                self.current.values.truncate(base);
                return Err(flow);
            }
        };
        self.current.values.truncate(base);
        let result = if let Then::Give(value) = then { value } else { result };
        if has_result {
            self.push(if result == Value::Nothing { NULL } else { result })?;
        }
        Ok(Step::Next)
    }

    fn constant(&mut self, class: ClassId, index: u16) -> Outcome {
        match self.link_at(class, index) {
            Link::Text(r) => return Ok(Value::Ref(r)),
            Link::Class(id) => return self.mirror(id).map(Value::Ref),
            Link::Open | Link::Static(..) | Link::Field(_) | Link::MissingField(_) | Link::Call(_) => {}
        }
        let file = self.file(class)?;
        Ok(match file.file.constant(index) {
            Some(Constant::Int(value)) => Value::Int(*value),
            Some(Constant::Float(value)) => Value::Float(*value),
            Some(Constant::Long(value)) => Value::Long(*value),
            Some(Constant::Double(value)) => Value::Double(*value),
            Some(Constant::String(text)) => {
                let units = file.file.text_units(*text).map_err(|_| CodeFault::BadConstant)?;
                let r = self.intern_units(units)?;
                self.set_link(class, index, Link::Text(r));
                Value::Ref(r)
            }
            Some(Constant::Class(_)) => {
                let id = self.resolve_class(class, index)?;
                Value::Ref(self.mirror(id)?)
            }
            Some(Constant::Text(_) | Constant::Member { .. } | Constant::NameAndType { .. } | Constant::Unused) | None => {
                return Err(CodeFault::BadConstant.into());
            }
        })
    }

    fn nested_array(&mut self, class: ClassId, lengths: &[i32]) -> Outcome<Ref> {
        let Some((length, rest)) = lengths.split_first() else { return Err(CodeFault::BadConstant.into()) };
        let Origin::Array(element) = self.class(class).origin else { return Err(CodeFault::BadConstant.into()) };
        let inner = match element {
            super::class::Element::Primitive(kind) => return self.new_array(kind, *length),
            super::class::Element::Class(inner) => inner,
        };
        let length = self.array_size(*length, size_of::<Ref>())?;
        // The outer array is on the heap before its parts are made, so each
        // is counted by the time the next takes memory.
        let array = self.allocate(class, Payload::Refs(vec![Ref::NULL; length]))?;
        if !rest.is_empty() {
            for at in 0..length {
                self.work(1)?;
                let part = self.nested_array(inner, rest)?;
                if let Payload::Refs(parts) = self.payload_mut(array)?
                    && let Some(place) = parts.get_mut(at)
                {
                    *place = part;
                }
            }
        }
        Ok(array)
    }

    fn array_load(&self, array: Ref, index: i32, kind: Kind) -> Outcome {
        let payload = self.payload(array)?;
        let Ok(at) = usize::try_from(index) else { return raise(Exc::ArrayIndex, index.to_string()) };
        let value = match (payload, kind) {
            (Payload::Bytes(v), Kind::Byte | Kind::Boolean) => v.get(at).map(|x| Value::Int(i32::from(*x))),
            (Payload::Chars(v), Kind::Char) => v.get(at).map(|x| Value::Int(i32::from(*x))),
            (Payload::Shorts(v), Kind::Short) => v.get(at).map(|x| Value::Int(i32::from(*x))),
            (Payload::Ints(v), Kind::Int) => v.get(at).map(|x| Value::Int(*x)),
            (Payload::Longs(v), Kind::Long) => v.get(at).map(|x| Value::Long(*x)),
            (Payload::Floats(v), Kind::Float) => v.get(at).map(|x| Value::Float(*x)),
            (Payload::Doubles(v), Kind::Double) => v.get(at).map(|x| Value::Double(*x)),
            (Payload::Refs(v), Kind::Reference) => v.get(at).map(|x| Value::Ref(*x)),
            _ => return Err(CodeFault::TypeMismatch.into()),
        };
        value.ok_or_else(|| Flow::Raise(Exc::ArrayIndex, index.to_string()))
    }

    fn array_store(&mut self, array: Ref, index: i32, kind: Kind, value: Value) -> Outcome<()> {
        if let (Kind::Reference, Value::Ref(stored)) = (kind, value)
            && let (Some(held), Some(object)) = (self.heap.get(array), self.heap.get(stored))
            && let Origin::Array(super::class::Element::Class(element)) = self.class(held.class).origin
            && !self.is_subclass(object.class, self.class(element).name)
        {
            return raise(Exc::ArrayStore, self.class(object.class).text.to_string());
        }
        let payload = self.payload_mut(array)?;
        let Ok(at) = usize::try_from(index) else { return raise(Exc::ArrayIndex, index.to_string()) };
        let done = match (payload, value) {
            (Payload::Bytes(v), Value::Int(x)) => v.get_mut(at).map(|place| *place = x as i8),
            (Payload::Chars(v), Value::Int(x)) => v.get_mut(at).map(|place| *place = x as u16),
            (Payload::Shorts(v), Value::Int(x)) => v.get_mut(at).map(|place| *place = x as i16),
            (Payload::Ints(v), Value::Int(x)) => v.get_mut(at).map(|place| *place = x),
            (Payload::Longs(v), Value::Long(x)) => v.get_mut(at).map(|place| *place = x),
            (Payload::Floats(v), Value::Float(x)) => v.get_mut(at).map(|place| *place = x),
            (Payload::Doubles(v), Value::Double(x)) => v.get_mut(at).map(|place| *place = x),
            (Payload::Refs(v), Value::Ref(x)) => v.get_mut(at).map(|place| *place = x),
            _ => return Err(CodeFault::TypeMismatch.into()),
        };
        done.ok_or_else(|| Flow::Raise(Exc::ArrayIndex, index.to_string()))
    }

    fn convert(&mut self, conversion: Conversion) -> Result<Value, CodeFault> {
        // Rust's float to integer casts saturate and turn NaN into zero, as
        // Java's do.
        Ok(match conversion {
            Conversion::I2L => Value::Long(i64::from(self.pop_int()?)),
            Conversion::I2F => Value::Float(self.pop_int()? as f32),
            Conversion::I2D => Value::Double(f64::from(self.pop_int()?)),
            Conversion::L2I => Value::Int(self.pop_long()? as i32),
            Conversion::L2F => Value::Float(self.pop_long()? as f32),
            Conversion::L2D => Value::Double(self.pop_long()? as f64),
            Conversion::F2I => Value::Int(self.pop_float()? as i32),
            Conversion::F2L => Value::Long(self.pop_float()? as i64),
            Conversion::F2D => Value::Double(f64::from(self.pop_float()?)),
            Conversion::D2I => Value::Int(self.pop_double()? as i32),
            Conversion::D2L => Value::Long(self.pop_double()? as i64),
            Conversion::D2F => Value::Float(self.pop_double()? as f32),
            Conversion::I2B => Value::Int(i32::from(self.pop_int()? as i8)),
            Conversion::I2C => Value::Int(i32::from(self.pop_int()? as u16)),
            Conversion::I2S => Value::Int(i32::from(self.pop_int()? as i16)),
        })
    }

    /// The virtual time the instructions run so far would take.
    pub(super) fn spent(&self, since: u64) -> u64 {
        self.instructions.saturating_sub(since).saturating_mul(INSTRUCTION_NS)
    }
}

#[derive(Clone, Copy)]
enum Pair {
    One(Value),
    Two(Value, Value),
}

fn holds(cond: Cond, left: i32, right: i32) -> bool {
    match cond {
        Cond::Eq => left == right,
        Cond::Ne => left != right,
        Cond::Lt => left < right,
        Cond::Ge => left >= right,
        Cond::Gt => left > right,
        Cond::Le => left <= right,
    }
}
