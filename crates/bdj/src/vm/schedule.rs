//! The scheduler: one thread runs at a time, for a fixed number of
//! instructions, in the order of the thread numbers. The clock moves with
//! the instructions run and jumps to the next thing due when no thread can
//! run, so a run never depends on the host's speed.

use super::class::{ClassId, InitState, Origin, Target};
use super::flow::{Exc, Flow, Outcome, Then, raise};
use super::heap::Payload;
use super::interp::Exit;
use super::thread::{AppId, Job, QueueKind, Role, State, Thread, ThreadId, Thrown, Ticket, TimerEntry, Work};
use super::value::{Ref, Value};
use super::{MAX_NATIVE_DEPTH, MS, Monitor, Vm};
use crate::classfile::ACC_SYNCHRONIZED;
use crate::error::BdjError;
use crate::limits::LimitKind;

/// Instructions a thread runs before another one gets a turn.
const SLICE: u64 = 20_000;

/// The shortest a sleeping thread is away, so that a loop of zero sleeps
/// lets the clock move.
const SHORTEST_SLEEP: u64 = 1_000;

impl Vm {
    // ----- threads -----

    pub fn spawn(&mut self, app: AppId, role: Role, object: Ref) -> Result<ThreadId, LimitKind> {
        if self.threads.len() >= self.limits.threads {
            return Err(LimitKind::Threads);
        }
        let id = ThreadId(self.next_thread);
        self.next_thread += 1;
        self.threads.insert(id, Thread { id, app, role, object, ..Thread::default() });
        Ok(id)
    }

    pub fn is_alive(&self, id: ThreadId) -> bool {
        self.current.id == id || self.threads.contains_key(&id)
    }

    pub fn thread_mut(&mut self, id: ThreadId) -> Option<&mut Thread> {
        if self.current.id == id { Some(&mut self.current) } else { self.threads.get_mut(&id) }
    }

    /// The thread that runs an application's calls of one kind.
    pub fn queue(&mut self, app: AppId, kind: QueueKind) -> Result<ThreadId, LimitKind> {
        let role = Role::Queue(kind);
        if self.current.app == app && self.current.role == role && self.current.id != ThreadId::default() {
            return Ok(self.current.id);
        }
        if let Some(thread) = self.threads.values().find(|thread| thread.app == app && thread.role == role) {
            return Ok(thread.id);
        }
        self.spawn(app, role, Ref::NULL)
    }

    /// Queues work for an application, `delay` nanoseconds from now.
    pub fn post(&mut self, app: AppId, kind: QueueKind, delay: u64, work: Work) -> Result<(), LimitKind> {
        let due = self.now.saturating_add(delay);
        let id = self.queue(app, kind)?;
        let job = Job { due, work };
        self.heap.grow(job.bytes() as u64, &self.limits)?;
        let Some(thread) = self.thread_mut(id) else { return Ok(()) };
        let at = thread.jobs.partition_point(|job| job.due <= due);
        let moved = at.min(thread.jobs.len() - at);
        thread.jobs.insert(at, job);
        self.charge(moved / 16);
        Ok(())
    }

    /// Queues a call of a listener's method on the thread of its application.
    pub fn notify_listener(
        &mut self,
        listener: Ref,
        kind: QueueKind,
        delay: u64,
        name: &'static str,
        descriptor: &'static str,
        event: Ref,
    ) -> Result<(), LimitKind> {
        let app = self.app_of(listener);
        self.post(app, kind, delay, Work::Call { receiver: listener, name, descriptor, arguments: vec![Value::Ref(event)] })
    }

    /// The application an object belongs to: the one that loaded its class.
    pub fn app_of(&self, object: Ref) -> AppId {
        let loader = self.heap.get(object).map(|object| self.class(object.class).loader.0).unwrap_or(0);
        if loader == 0 { self.current.app } else { AppId(loader) }
    }

    /// Drops every thread of an application. Monitors they hold are freed.
    pub fn drop_threads(&mut self, app: AppId) {
        let gone: Vec<ThreadId> = self.threads.values().filter(|thread| thread.app == app).map(|thread| thread.id).collect();
        self.threads.retain(|_, thread| thread.app != app);
        self.monitors.retain(|_, monitor| !gone.contains(&monitor.owner));
        if self.current.app == app {
            self.current.jobs.clear();
            self.current.timers.clear();
        }
    }

    // ----- waiting -----

    pub fn sleep(&mut self, time: u64) -> Outcome {
        if std::mem::take(&mut self.current.interrupted) {
            return raise(Exc::Interrupted, "sleep");
        }
        self.current.state = State::Sleeping(self.now.saturating_add(time.max(SHORTEST_SLEEP)));
        Err(Flow::Block)
    }

    /// Lets the other threads run for a while, then throws.
    pub fn raise_later(&mut self, time: u64, exception: Exc, message: &str) -> Outcome {
        if self.nested > 0 {
            return raise(exception, message);
        }
        self.current.pending = Some(Thrown::New(exception));
        self.current.state = State::Sleeping(self.now.saturating_add(time));
        Err(Flow::Block)
    }

    /// `Object.wait`; a time of 0 waits for a notification only.
    pub fn wait(&mut self, object: Ref, time: u64) -> Outcome {
        let me = self.current.id;
        let holds = match self.monitors.get(&object) {
            Some(monitor) if monitor.owner == me => monitor.count,
            _ => return raise(Exc::IllegalMonitor, "wait"),
        };
        if std::mem::take(&mut self.current.interrupted) {
            return raise(Exc::Interrupted, "wait");
        }
        if self.nested > 0 {
            return Ok(Value::Nothing);
        }
        self.monitors.remove(&object);
        self.next_wait += 1;
        let until = if time == 0 { None } else { Some(self.now.saturating_add(time)) };
        self.current.state = State::Waiting { object, until, holds, order: self.next_wait };
        Err(Flow::Block)
    }

    pub fn notify(&mut self, object: Ref, all: bool) -> Outcome {
        if self.monitors.get(&object).is_none_or(|monitor| monitor.owner != self.current.id) {
            return raise(Exc::IllegalMonitor, "notify");
        }
        let mut waiting: Vec<(u64, ThreadId, u32)> = self
            .threads
            .values()
            .filter_map(|thread| match thread.state {
                State::Waiting { object: on, holds, order, .. } if on == object => Some((order, thread.id, holds)),
                _ => None,
            })
            .collect();
        waiting.sort_unstable();
        let count = if all { waiting.len() } else { 1 };
        for (_, id, holds) in waiting.into_iter().take(count) {
            if let Some(thread) = self.threads.get_mut(&id) {
                thread.state = State::Regaining { object, holds };
            }
        }
        Ok(Value::Nothing)
    }

    /// `Thread.join`; a time of 0 waits until the thread ends.
    pub fn join(&mut self, thread: ThreadId, time: u64) -> Outcome {
        if self.nested > 0 || !self.is_alive(thread) || thread == self.current.id {
            return Ok(Value::Nothing);
        }
        if std::mem::take(&mut self.current.interrupted) {
            return raise(Exc::Interrupted, "join");
        }
        let until = if time == 0 { None } else { Some(self.now.saturating_add(time)) };
        self.current.state = State::Joining { thread, until };
        Err(Flow::Block)
    }

    /// Runs an object's `run` on a queue of the application, after what is
    /// queued there already, and waits until it is done. What it throws comes
    /// out of the call inside an `InvocationTargetException`.
    pub fn hand_over(&mut self, kind: QueueKind, task: Ref) -> Outcome {
        if self.nested > 0 {
            // A platform callback cannot wait for another thread, so the work
            // is done here.
            return match self.call(task, "run", "()V", &[]) {
                Err(Flow::Throw(cause)) => Err(Flow::Throw(self.wrapped(cause)?)),
                Err(Flow::Raise(exception, message)) => {
                    let cause = self.throwable(exception, &message)?;
                    Err(Flow::Throw(self.wrapped(cause)?))
                }
                result => result.map(|_| Value::Nothing),
            };
        }
        if std::mem::take(&mut self.current.interrupted) {
            return raise(Exc::Interrupted, "invokeAndWait");
        }
        let app = self.current.app;
        let queue = self.queue(app, kind)?;
        self.next_wait += 1;
        let ticket = Ticket(self.next_wait);
        self.post(app, kind, 0, Work::Handed { task, ticket })?;
        self.current.state = State::Handing { queue, ticket };
        Err(Flow::Block)
    }

    fn wrapped(&mut self, cause: Ref) -> Outcome<Ref> {
        let exception = self.make("java/lang/reflect/InvocationTargetException", &[])?;
        if let Payload::Throwable { cause: place, .. } = self.payload_mut(exception)? {
            *place = cause;
        }
        Ok(exception)
    }

    /// Wakes the thread that waits for the work that just ended. It may have
    /// been interrupted and gone on.
    fn hand_back(&mut self, ticket: Ticket, thrown: Option<Ref>) -> Outcome<()> {
        let waits = |thread: &Thread| matches!(thread.state, State::Handing { ticket: other, .. } if other == ticket);
        let Some(id) = self.threads.values().find(|thread| waits(thread)).map(|thread| thread.id) else { return Ok(()) };
        let exception = match thrown {
            Some(cause) => Some(self.wrapped(cause)?),
            None => None,
        };
        if let Some(thread) = self.threads.get_mut(&id) {
            thread.state = State::Runnable;
            thread.pending = exception.map(Thrown::Made);
        }
        Ok(())
    }

    pub fn interrupt(&mut self, id: ThreadId) {
        let Some(thread) = self.thread_mut(id) else { return };
        let state = match thread.state {
            State::Sleeping(_) | State::Joining { .. } | State::Handing { .. } => State::Runnable,
            State::Waiting { object, holds, .. } => State::Regaining { object, holds },
            State::Runnable | State::Entering(_) | State::Regaining { .. } | State::Initializing(_) => {
                thread.interrupted = true;
                return;
            }
        };
        thread.state = state;
        thread.pending = thread.pending.or(Some(Thrown::New(Exc::Interrupted)));
    }

    // ----- the clock and the turns -----

    /// Parks the thread while a method that is about to be called is
    /// synchronized on a monitor another thread holds.
    pub fn await_monitor(&mut self, receiver: Ref, name: &str, descriptor: &str) -> Outcome<()> {
        let Some(Target::Java { class, method }) = self.disc_method(receiver, name, descriptor)? else { return Ok(()) };
        if self.nested > 0 || self.is_free(receiver, self.current.id) || !self.is_synchronized(class, method) {
            return Ok(());
        }
        self.current.state = State::Entering(receiver);
        Err(Flow::Park)
    }

    fn is_synchronized(&self, class: ClassId, method: u32) -> bool {
        match &self.class(class).origin {
            Origin::Disc(disc) => disc.file.methods.get(method as usize).is_some_and(|method| method.access & ACC_SYNCHRONIZED != 0),
            Origin::Platform(_) | Origin::Unknown | Origin::Array(_) | Origin::Primitive => false,
        }
    }

    fn is_free(&self, object: Ref, thread: ThreadId) -> bool {
        self.monitors.get(&object).is_none_or(|monitor| monitor.owner == thread)
    }

    /// When a thread can next run; `None` when only another thread or the
    /// player can wake it.
    fn wake_time(&self, thread: &Thread) -> Option<u64> {
        let when = |ready: bool| if ready { Some(0) } else { None };
        match thread.state {
            State::Runnable if !thread.frames.is_empty() => Some(0),
            State::Runnable => match thread.role {
                Role::Java => Some(0),
                Role::Queue(_) => thread.jobs.front().map(|job| job.due),
                Role::Timer => thread.timers.iter().map(|timer| timer.due).min(),
            },
            State::Sleeping(until) => Some(until),
            State::Entering(object) | State::Regaining { object, .. } => when(self.is_free(object, thread.id)),
            State::Waiting { until, .. } => until,
            State::Joining { thread, until } => {
                if self.is_alive(thread) {
                    until
                } else {
                    Some(0)
                }
            }
            // The work was dropped with its queue.
            State::Handing { queue, .. } => when(!self.is_alive(queue)),
            State::Initializing(class) => when(!matches!(self.class(class).init, InitState::Running(_))),
        }
    }

    /// Runs the machine until the clock reaches `time` or the run is over.
    pub fn run_until(&mut self, time: u64) -> Result<(), BdjError> {
        let mut last = ThreadId::default();
        loop {
            if self.instructions > self.limits.instructions {
                return Err(BdjError::Limit { which: LimitKind::Instructions });
            }
            if self.now > self.limits.virtual_time_ns {
                return Err(BdjError::Limit { which: LimitKind::VirtualTime });
            }
            if self.record.is_full() {
                return Err(BdjError::Limit { which: LimitKind::Events });
            }
            let player = self.advance_player()?;
            if self.now >= time || self.player.is_over() {
                return Ok(());
            }
            let mut next = player.unwrap_or(u64::MAX).min(time);
            let mut first = None;
            let mut chosen = None;
            for (id, thread) in &self.threads {
                let Some(wake) = self.wake_time(thread) else { continue };
                if wake > self.now {
                    next = next.min(wake);
                } else if *id > last {
                    chosen = Some(*id);
                    break;
                } else if first.is_none() {
                    first = Some(*id);
                }
            }
            match chosen.or(first) {
                Some(id) => {
                    last = id;
                    self.turn(id)?;
                    if self.heap.wants_collection() {
                        self.collect();
                    }
                }
                None => self.now = next.max(self.now + 1),
            }
        }
    }

    /// Gives one thread its share.
    fn turn(&mut self, id: ThreadId) -> Result<(), BdjError> {
        let Some(thread) = self.threads.remove(&id) else { return Ok(()) };
        let since = self.instructions;
        self.current = thread;
        let ended = self.share();
        self.now += self.spent(since).max(1);
        let thread = std::mem::take(&mut self.current);
        if !ended? {
            self.threads.insert(id, thread);
        }
        Ok(())
    }

    /// Runs the current thread. True when the thread is finished.
    fn share(&mut self) -> Result<bool, BdjError> {
        let me = self.current.id;
        match std::mem::take(&mut self.current.state) {
            State::Waiting { object, holds, .. } | State::Regaining { object, holds } => {
                if !self.is_free(object, me) {
                    self.current.state = State::Regaining { object, holds };
                    return Ok(false);
                }
                self.monitors.insert(object, Monitor { owner: me, count: holds });
            }
            State::Runnable | State::Sleeping(_) | State::Entering(_) | State::Joining { .. } | State::Handing { .. } | State::Initializing(_) => {}
        }
        if self.current.frames.is_empty() {
            self.current.pending = None;
            if self.current.role == Role::Java || self.is_dropped(self.current.app) {
                return Ok(true);
            }
            if !self.next_job()? {
                return Ok(false);
            }
        }
        if let Some(exception) = self.current.pending.take() {
            // The waiting call was left behind when the thread paused.
            if let Some(frame) = self.current.frames.last_mut() {
                frame.pc = frame.pc.saturating_sub(1);
            }
            let exception = match exception {
                Thrown::New(exception) => self.throwable(exception, "").map_err(|flow| self.fail(flow))?,
                Thrown::Made(exception) => exception,
            };
            if let Some(exception) = self.unwind(exception, 0)? {
                return self.job_done(Some(exception));
            }
        }
        match self.execute(0, SLICE)? {
            Exit::Returned(_) => self.job_done(None),
            Exit::Threw(exception) => self.job_done(Some(exception)),
            Exit::Paused => Ok(false),
        }
    }

    fn job_done(&mut self, exception: Option<Ref>) -> Result<bool, BdjError> {
        if let Some(step) = self.current.step.take() {
            self.app_step_done(self.current.app, step, exception).map_err(|flow| self.fail(flow))?;
        } else if let Some(ticket) = self.current.handed.take() {
            self.hand_back(ticket, exception).map_err(|flow| self.fail(flow))?;
        } else if let Some(exception) = exception {
            self.record_exception(exception);
        }
        Ok(self.current.role == Role::Java)
    }

    /// Puts what an exception says into the record.
    pub fn record_exception(&mut self, exception: Ref) {
        let class = self.class_text(exception).to_string();
        let mut message = match self.payload(exception) {
            Ok(super::heap::Payload::Throwable { message, .. }) => self.text_or_empty(*message),
            _ => String::new(),
        };
        message.truncate(message.char_indices().nth(200).map(|(at, _)| at).unwrap_or(message.len()));
        // What this takes is counted here; when it is too much the next thing
        // to take memory fails.
        let _ = self.heap.grow((class.len() + message.len()) as u64, &self.limits);
        self.record.exception(self.now, class, message);
    }

    /// Takes the next job of a queue or timer thread and sets up its frames.
    /// False when nothing is due.
    fn next_job(&mut self) -> Result<bool, BdjError> {
        let (work, timer) = match self.current.role {
            Role::Java => return Ok(false),
            Role::Queue(_) => {
                if self.current.jobs.front().is_none_or(|job| job.due > self.now) {
                    return Ok(false);
                }
                let Some(job) = self.current.jobs.pop_front() else { return Ok(false) };
                (job.work, None)
            }
            Role::Timer => {
                let due = self.current.timers.iter().enumerate().min_by_key(|(_, timer)| timer.due).filter(|(_, timer)| timer.due <= self.now);
                let Some((at, entry)) = due.map(|(at, timer)| (at, *timer)) else { return Ok(false) };
                if entry.period == 0 {
                    self.current.timers.remove(at);
                } else if let Some(timer) = self.current.timers.get_mut(at) {
                    timer.due = entry.due.saturating_add(entry.period).max(self.now);
                }
                (Work::Call { receiver: entry.task, name: "run", descriptor: "()V", arguments: Vec::new() }, Some(entry))
            }
        };
        let started = 'started: {
            match &work {
                Work::Call { receiver, name, descriptor, arguments } => self.start_call(*receiver, name, descriptor, arguments),
                Work::Handed { task, ticket } => {
                    let ticket = *ticket;
                    let ended = match self.start_call(*task, "run", "()V", &[]) {
                        Ok(true) => {
                            self.current.handed = Some(ticket);
                            None
                        }
                        Ok(false) => Some(None),
                        Err(Flow::Throw(exception)) => Some(Some(exception)),
                        Err(Flow::Raise(kind, message)) => Some(Some(self.throwable(kind, &message).map_err(|flow| self.fail(flow))?)),
                        Err(flow @ (Flow::Block | Flow::Park | Flow::Retry | Flow::Invoke(_) | Flow::Fault(_) | Flow::Fail(_))) => break 'started Err(flow),
                    };
                    match ended {
                        None => Ok(true),
                        Some(exception) => self.hand_back(ticket, exception).map(|()| false),
                    }
                }
                Work::App(step) => {
                    let step = *step;
                    match self.app_step(self.current.app, step) {
                        Ok(started) => {
                            self.current.step = Some(step);
                            if started { Ok(true) } else { self.job_done(None).map(|_| false).map_err(Flow::from) }
                        }
                        Err(Flow::Throw(exception)) => {
                            self.current.step = Some(step);
                            self.job_done(Some(exception)).map(|_| false).map_err(Flow::from)
                        }
                        Err(Flow::Raise(kind, message)) => {
                            let exception = self.throwable(kind, &message).map_err(|flow| self.fail(flow))?;
                            self.current.step = Some(step);
                            self.job_done(Some(exception)).map(|_| false).map_err(Flow::from)
                        }
                        Err(flow) => Err(flow),
                    }
                }
            }
        };
        match started {
            Ok(started) => Ok(started),
            Err(Flow::Park) => {
                // The method is synchronized and its monitor is held: the
                // job goes back until the monitor is free.
                match timer {
                    Some(entry) => {
                        self.current.timers.retain(|timer| timer.task != entry.task || timer.period == 0);
                        self.current.timers.push(entry);
                    }
                    None => self.current.jobs.push_front(Job { due: self.now, work }),
                }
                Ok(false)
            }
            Err(Flow::Block | Flow::Retry | Flow::Invoke(_)) => Ok(false),
            Err(Flow::Throw(exception)) => {
                self.record_exception(exception);
                Ok(false)
            }
            Err(Flow::Raise(kind, message)) => {
                let exception = self.throwable(kind, &message).map_err(|flow| self.fail(flow))?;
                self.record_exception(exception);
                Ok(false)
            }
            Err(flow @ (Flow::Fault(_) | Flow::Fail(_))) => Err(self.fail(flow)),
        }
    }

    /// Sets up a call on the current, empty thread. False when the method is
    /// the platform's own and has already run.
    pub fn start_call(&mut self, receiver: Ref, name: &str, descriptor: &str, arguments: &[Value]) -> Outcome<bool> {
        let class = self.object(receiver)?.class;
        let (name, descriptor) = (self.names.intern(name), self.names.intern(descriptor));
        let mut target = self.find_method(class, name, descriptor)?;
        let mut all = Vec::with_capacity(arguments.len() + 1);
        all.push(Value::Ref(receiver));
        all.extend_from_slice(arguments);
        for _ in 0..MAX_NATIVE_DEPTH {
            if let Target::Java { class, method } = target {
                self.push_frame(class, method, &all, Then::Push)?;
                return Ok(true);
            }
            match self.run_target(target, &all) {
                // A platform method that hands over to another one.
                Err(Flow::Invoke(invocation)) => (target, all) = (invocation.target, invocation.arguments),
                result => return result.map(|_| false),
            }
        }
        Err(LimitKind::CallDepth.into())
    }

    /// Starts a `java.lang.Thread`: its own `run`, or its target's.
    pub fn start_thread(&mut self, object: Ref, target: Ref) -> Outcome<Option<ThreadId>> {
        let own = self.disc_method(object, "run", "()V")?;
        let (receiver, method) = match own {
            Some(method) => (object, Some(method)),
            None => (target, self.disc_method(target, "run", "()V")?),
        };
        let Some(super::class::Target::Java { class, method }) = method else { return Ok(None) };
        let id = self.spawn(self.current.app, Role::Java, object)?;
        // The first frame goes on the new thread, so the two change places
        // while it is set up.
        let Some(thread) = self.threads.remove(&id) else { return Ok(None) };
        let starter = std::mem::replace(&mut self.current, thread);
        let pushed = self.push_frame(class, method, &[Value::Ref(receiver)], Then::Push);
        let thread = std::mem::replace(&mut self.current, starter);
        self.threads.insert(id, thread);
        match pushed {
            Ok(()) => Ok(Some(id)),
            // `run` is synchronized on a held monitor. The new thread has no
            // frame yet, so the starter waits for the monitor instead.
            Err(Flow::Park) => {
                self.threads.remove(&id);
                self.current.state = State::Runnable;
                raise(Exc::IllegalState, "run is locked")
            }
            Err(flow) => {
                self.threads.remove(&id);
                Err(flow)
            }
        }
    }

    pub fn add_timer(&mut self, id: ThreadId, delay: u64, period: u64, task: Ref) -> Result<(), LimitKind> {
        self.heap.grow(size_of::<TimerEntry>() as u64, &self.limits)?;
        let due = self.now.saturating_add(delay.max(MS / 1000));
        if let Some(thread) = self.thread_mut(id) {
            thread.timers.push(TimerEntry { due, period, task });
        }
        Ok(())
    }

    /// Takes a task out of every timer.
    pub fn cancel_task(&mut self, task: Ref) -> bool {
        let mut found = false;
        for thread in self.threads.values_mut().chain(std::iter::once(&mut self.current)) {
            let before = thread.timers.len();
            thread.timers.retain(|timer| timer.task != task);
            found |= thread.timers.len() != before;
        }
        found
    }

    /// The `java.lang.Thread` of the current thread.
    pub fn current_thread(&mut self) -> Outcome<Ref> {
        if self.current.object.is_null() {
            let id = self.current.id;
            let name = self.string("player")?;
            let name = if let Value::Ref(name) = name { name } else { Ref::NULL };
            self.current.object = self.make_with("java/lang/Thread", super::heap::Payload::Thread { target: Ref::NULL, name, id: Some(id) })?;
        }
        Ok(self.current.object)
    }
}
