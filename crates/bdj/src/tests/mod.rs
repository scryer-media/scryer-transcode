//! Runs small programs assembled here on discs made in memory.

mod assemble;
mod bounds;
mod drawing;
mod events;
mod layout;
mod limits;
pub(crate) mod menu;
mod programs;

use crate::disc::MemoryDisc;
use crate::limits::Limits;
use crate::machine::{Step, run_script};
use crate::record::{EventKind, Register, RunRecord};
use assemble::{ClassBuilder, Code, PUBLIC, STATIC, disc, op};
use std::rc::Rc;

const MAIN: &str = "sample/Main";
const SECOND: u64 = 1_000_000_000;

/// An xlet that does nothing yet but has `out(register, value)`, which tells
/// the test a number.
fn xlet() -> ClassBuilder {
    let mut class = ClassBuilder::new(MAIN, "java/lang/Object");
    class.implements("javax/tv/xlet/Xlet").constructor();
    lifecycle(&mut class);
    class
}

fn lifecycle(class: &mut ClassBuilder) {
    class
        .method(PUBLIC, "initXlet", "(Ljavax/tv/xlet/XletContext;)V", |code| {
            code.op(op::RETURN);
        })
        .method(PUBLIC, "pauseXlet", "()V", |code| {
            code.op(op::RETURN);
        })
        .method(PUBLIC, "destroyXlet", "(Z)V", |code| {
            code.op(op::RETURN);
        })
        .method(PUBLIC | STATIC, "out", "(II)V", |code| {
            code.call(op::STATIC, "org/bluray/system/RegisterAccess", "getInstance", "()Lorg/bluray/system/RegisterAccess;")
                .local(op::ILOAD, 0)
                .local(op::ILOAD, 1)
                .call(op::VIRTUAL, "org/bluray/system/RegisterAccess", "setGPR", "(II)V")
                .op(op::RETURN);
        });
}

/// Tells the number on the stack, which `value` leaves there.
fn out(code: &mut Code, register: i32, value: impl FnOnce(&mut Code)) {
    code.int(register);
    value(code);
    code.call(op::STATIC, MAIN, "out", "(II)V");
}

fn program(write: impl FnOnce(&mut Code)) -> ClassBuilder {
    let mut class = xlet();
    class.method(PUBLIC, "startXlet", "()V", |code| {
        write(code);
        code.op(op::RETURN);
    });
    class
}

fn run_with(disc: MemoryDisc, limits: Limits) -> RunRecord {
    run_script(Rc::new(disc), limits, &[Step::Wait(10 * SECOND)]).expect("a disc that starts")
}

fn run(classes: &[(String, Vec<u8>)]) -> RunRecord {
    run_with(disc("sample.Main", classes), Limits::default())
}

/// What a program told, in order.
fn told(record: &RunRecord) -> Vec<(u16, i32)> {
    record
        .events
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::RegisterWritten { register: Register::General(register), value } => Some((register, value)),
            _ => None,
        })
        .collect()
}
