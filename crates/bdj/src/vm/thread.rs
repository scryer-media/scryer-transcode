//! Green threads.
//!
//! A thread's value stack holds the locals and operands of all its frames
//! and grows with them; `Limits::call_depth` bounds the frames and
//! `Limits::heap_bytes` what they and the queued calls take.

use super::class::ClassId;
use super::flow::{Exc, Then};
use super::value::{Ref, Value};
use crate::code::Code;
use crate::player::app::AppStep;
use std::collections::VecDeque;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct ThreadId(pub u32);

/// An application instance; 0 is the player itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct AppId(pub u32);

#[derive(Clone, Debug)]
pub(crate) struct Frame {
    pub class: ClassId,
    pub method: u32,
    pub code: Rc<Code>,
    /// The operation being run.
    pub pc: usize,
    pub locals: usize,
    /// Where the operand stack starts in the thread's values.
    pub stack: usize,
    /// The monitor of a synchronized method.
    pub lock: Ref,
    pub then: Then,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum State {
    #[default]
    Runnable,
    Sleeping(u64),
    /// Wants a monitor that is held.
    Entering(Ref),
    /// In `Object.wait`, with the order it began waiting in.
    Waiting {
        object: Ref,
        until: Option<u64>,
        holds: u32,
        order: u64,
    },
    /// Woken from `wait`, and needs the monitor back.
    Regaining {
        object: Ref,
        holds: u32,
    },
    Joining {
        thread: ThreadId,
        until: Option<u64>,
    },
    /// Waits for work it gave a queue.
    Handing {
        queue: ThreadId,
        ticket: Ticket,
    },
    /// Another thread runs the static initializer of the class.
    Initializing(ClassId),
}

/// Tells one piece of work a thread waits for from the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ticket(pub u64);

/// What a thread throws when it next runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Thrown {
    New(Exc),
    Made(Ref),
}

/// What a thread is for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Role {
    /// Started by disc code.
    #[default]
    Java,
    /// Runs the calls the player queues for an application.
    Queue(QueueKind),
    Timer,
}

/// The queues of an application. Calls in one queue run in order; there is
/// no order between queues.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum QueueKind {
    Lifecycle,
    Media,
    Callback,
    UserEvent,
    Awt,
}

/// A call the player makes into disc code.
#[derive(Clone, Debug)]
pub(crate) struct Job {
    pub due: u64,
    pub work: Work,
}

#[derive(Clone, Debug)]
pub(crate) enum Work {
    Call {
        receiver: Ref,
        name: &'static str,
        descriptor: &'static str,
        arguments: Vec<Value>,
    },
    App(AppStep),
    /// The `run` of an object, for a thread that waits for its end.
    Handed {
        task: Ref,
        ticket: Ticket,
    },
}

/// A scheduled `java.util.TimerTask`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TimerEntry {
    pub due: u64,
    pub period: u64,
    pub task: Ref,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Thread {
    pub id: ThreadId,
    pub app: AppId,
    pub role: Role,
    /// The `java.lang.Thread`, made when disc code first asks for it.
    pub object: Ref,
    pub frames: Vec<Frame>,
    pub values: Vec<Value>,
    pub state: State,
    pub interrupted: bool,
    /// Thrown when the thread next runs.
    pub pending: Option<Thrown>,
    /// Grows with events the application has not handled yet; counted with
    /// the heap.
    pub jobs: VecDeque<Job>,
    pub timers: Vec<TimerEntry>,
    /// The application step the running job belongs to.
    pub step: Option<AppStep>,
    /// The waiting thread's ticket, when the running job was handed over.
    pub handed: Option<Ticket>,
}

impl Job {
    /// Memory it holds.
    pub fn bytes(&self) -> usize {
        let arguments = if let Work::Call { arguments, .. } = &self.work { arguments.capacity() } else { 0 };
        size_of::<Job>() + arguments * size_of::<Value>()
    }
}

impl Thread {
    /// Memory it holds, room kept for more included.
    pub fn bytes(&self) -> u64 {
        let arguments: usize = self.jobs.iter().map(|job| job.bytes() - size_of::<Job>()).sum();
        let bytes = size_of::<Thread>()
            + self.frames.capacity() * size_of::<Frame>()
            + self.values.capacity() * size_of::<Value>()
            + self.jobs.capacity() * size_of::<Job>()
            + arguments
            + self.timers.capacity() * size_of::<TimerEntry>();
        bytes as u64
    }

    pub fn trace(&self, visit: &mut Vec<Ref>) {
        visit.push(self.object);
        visit.extend(self.values.iter().filter_map(|value| if let Value::Ref(r) = value { Some(*r) } else { None }));
        for frame in &self.frames {
            visit.push(frame.lock);
            if let Then::Give(Value::Ref(r)) = frame.then {
                visit.push(r);
            }
        }
        match self.state {
            State::Entering(object) | State::Waiting { object, .. } | State::Regaining { object, .. } => visit.push(object),
            State::Runnable | State::Sleeping(_) | State::Joining { .. } | State::Handing { .. } | State::Initializing(_) => {}
        }
        for job in &self.jobs {
            match &job.work {
                Work::Call { receiver, arguments, .. } => {
                    visit.push(*receiver);
                    visit.extend(arguments.iter().filter_map(|value| if let Value::Ref(r) = value { Some(*r) } else { None }));
                }
                Work::Handed { task, .. } => visit.push(*task),
                Work::App(_) => {}
            }
        }
        if let Some(Thrown::Made(exception)) = self.pending {
            visit.push(exception);
        }
        visit.extend(self.timers.iter().map(|timer| timer.task));
    }
}
