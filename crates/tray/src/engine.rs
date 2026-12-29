//! Runs the worker and speaks to it over its control channel.
//!
//! One thread owns all of it. What reaches it, from the window, from the
//! worker and from a look at a disk, comes over one bounded channel, and what
//! it knows goes out as one [`Snapshot`]; the window is woken for a new one.
//! The worker has two threads of its own, one for each pipe, which end with
//! those pipes. Nothing else here knows that the worker is a child process.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use scryer_desktop_shell::child::{Backoff, Child, End, Pipes, Program, Reaper, StartError};
use scryer_desktop_shell::files;
use scryer_transcode_link::control::{
    CONTROL_PROTOCOL, ConfigSettings, Frame, FrameReader, Message, RefusalCode, Reply, Request, SecretText, TakesEffect, WorkerStatus, decode_reply,
    encode_request,
};
use scryer_transcode_link::enrol::CoreCertificate;
use scryer_transcode_link::exit;
use scryer_transcode_link::version::Semver;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::pairing::key_of;
use crate::profile::{Log, Profile, WORKER_FILE};
use crate::status::{Ending, Failure, Follow, Status};

/// How long a worker told to stop is given: its own bound for its passes,
/// and what each pass may take of it to stop its ffmpeg, with some room.
pub const STOP: Duration = exit::STOP_BOUND.saturating_add(Duration::from_secs(35));
/// A worker that does not answer the first request in this time is killed.
const HELLO: Duration = Duration::from_secs(60);
/// The worker speaks when something changes. One that said nothing for this
/// long is asked how it is.
const ASK_AGAIN: Duration = Duration::from_secs(20);
/// One that does not answer that in this time is not known to be well.
const ANSWER: Duration = Duration::from_secs(40);
/// A worker that closed its output is about to end.
const LAST_STEPS: Duration = Duration::from_secs(5);
/// What waits for the engine. The worker's reader waits when it is full, and
/// the window's request is refused.
const MAX_INPUTS: usize = 64;
/// Requests on their way to the worker, or not answered yet.
const MAX_REQUESTS: usize = 32;
/// A worker's settings hold no more drives.
pub const MAX_DRIVES: usize = 64;

/// What the window asks.
#[derive(Debug)]
pub enum Command {
    Enrol(SecretText, CoreCertificate),
    /// Take any certificate from the Scryer the worker is enrolled with, and
    /// connect at once.
    AnyCertificate,
    Pause(bool),
    /// Write these into the worker's settings file.
    Save(Edit),
    /// Say which key the worker shows to a Scryer.
    Identity,
    /// Keep a MakeMKV key, or let it go.
    MakemkvKey(Option<SecretText>),
    /// Say how much is free where this folder is or would be.
    Look(PathBuf),
    /// Start the worker again, or one that is not running.
    Restart,
    /// Take no new job from now on, for an update.
    Drain,
    /// Take jobs again after a drain.
    TakeJobs,
    /// Stop the worker and start none until asked to: the app is replaced.
    MakeWay,
}

/// A change of the settings the window shows. The rest of the file stays as
/// it is at the time of the change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    Scratch(String),
    All(Box<Shown>),
}

/// The worker's settings the window shows. An empty text is the default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    pub name: String,
    pub scratch: String,
    pub floor_gib: Option<u64>,
    pub hardware_only: bool,
    /// What the person chose; `None` while it is left to the worker, which
    /// reads discs where it finds a drive.
    pub optical: Option<bool>,
    pub drives: Vec<String>,
    pub makemkv: String,
    pub registered: bool,
}

impl Shown {
    /// Of a file in `dir`, where its paths start.
    pub fn of(settings: &ConfigSettings, dir: &Path) -> Self {
        Self {
            name: settings.name.clone().unwrap_or_default(),
            scratch: settings.scratch_path.as_ref().map(|p| dir.join(p).to_string_lossy().into_owned()).unwrap_or_default(),
            floor_gib: settings.scratch_floor_gib,
            hardware_only: settings.hardware_only.unwrap_or_default(),
            optical: settings.optical_enabled,
            drives: settings.optical_drives.clone().unwrap_or_default(),
            makemkv: settings.optical_makemkv.clone().unwrap_or_default(),
            registered: settings.optical_makemkv_registered.unwrap_or_default(),
        }
    }
}

impl Edit {
    fn scratch(&self) -> &str {
        match self {
            Self::Scratch(path) => path,
            Self::All(shown) => &shown.scratch,
        }
    }

    fn apply(&self, settings: &mut ConfigSettings, dir: &Path) {
        let text = |t: &str| Some(t.trim()).filter(|t| !t.is_empty()).map(str::to_string);
        // What is not changed keeps the spelling it has in the file.
        if *self.scratch() != Shown::of(settings, dir).scratch {
            settings.scratch_path = text(self.scratch());
        }
        let Self::All(shown) = self else { return };
        settings.name = text(&shown.name);
        settings.scratch_floor_gib = shown.floor_gib;
        let set = |is: bool, was: Option<bool>| if is { Some(true) } else { was.map(|_| false) };
        settings.hardware_only = set(shown.hardware_only, settings.hardware_only);
        settings.optical_enabled = shown.optical;
        settings.optical_makemkv_registered = set(shown.registered, settings.optical_makemkv_registered);
        settings.optical_makemkv = text(&shown.makemkv);
        let drives: Vec<String> = shown.drives.iter().filter_map(|d| text(d)).take(MAX_DRIVES).collect();
        settings.optical_drives = (!drives.is_empty()).then_some(drives);
    }
}

/// How something the window asked went.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Outcome {
    /// Not asked, or not since the last change.
    #[default]
    None,
    Busy,
    Done,
    Failed(Failure),
}

/// What is free where a folder is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Room {
    pub folder: PathBuf,
    /// `None` where the system does not say.
    pub free: Option<u64>,
}

/// All the window shows of the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub status: Status,
    /// What the running worker said last.
    pub worker: Option<WorkerStatus>,
    pub worker_version: Option<Semver>,
    /// Its settings file as last read, and how often it was read.
    pub settings: Option<ConfigSettings>,
    pub settings_read: u64,
    pub enrol: Outcome,
    /// Enrolments that went well since the start.
    pub enrolled: u64,
    /// Enrolments that did not.
    pub not_enrolled: u64,
    /// The fingerprint of the worker's key as last asked for, and how often
    /// that was answered.
    pub identity: Option<Result<[u8; 32], Failure>>,
    pub identified: u64,
    pub save: Outcome,
    /// Changes of the settings that went well since the start.
    pub saved: u64,
    pub key: Outcome,
    /// How often the worker did not do as it was asked for an update: to take
    /// no new job, or to take jobs again. Raised a while after it happened, so
    /// what asks again on it does not do so without a pause.
    pub steps_failed: u64,
    /// Something was written that the running worker does not follow yet.
    pub restart_needed: bool,
    pub room: Option<Room>,
    /// The worker is gone and the engine ended.
    pub over: bool,
}

impl Snapshot {
    fn new() -> Self {
        Self {
            status: Status::Starting,
            worker: None,
            worker_version: None,
            settings: None,
            settings_read: 0,
            enrol: Outcome::None,
            enrolled: 0,
            not_enrolled: 0,
            identity: None,
            identified: 0,
            save: Outcome::None,
            saved: 0,
            key: Outcome::None,
            steps_failed: 0,
            restart_needed: false,
            room: None,
            over: false,
        }
    }

    /// Jobs the worker holds.
    pub fn jobs(&self) -> u32 {
        self.worker.as_ref().map_or(0, |w| w.jobs)
    }

    pub fn paused(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| w.paused)
    }

    /// It is, or was, connected to a Scryer.
    pub fn connected_once(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| w.core.is_some())
    }
}

enum Input {
    Command(Command),
    /// From the worker started as this one.
    Reply(u64, Box<Reply>),
    /// A frame that is not a reply.
    Garbled(u64),
    Closed(u64),
    Room(Room),
    /// Something is in the slot of its own that [`Engine::quit`] has.
    Quit,
}

/// By when everything has to be over, once the engine was told to quit. It
/// is beside the queue, so that it is never refused for what waits there.
type Quit = Arc<Mutex<Option<Instant>>>;

/// The engine, for the window's thread. Dropping it does not end it.
pub struct Engine {
    input: SyncSender<Input>,
    shared: Arc<Mutex<Snapshot>>,
    quit: Quit,
    thread: Option<JoinHandle<()>>,
}

impl Engine {
    /// Start the worker `exe` on the settings of `profile`. `changed` is
    /// called from the engine's thread.
    pub fn start(exe: PathBuf, profile: &Profile, changed: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        Self::start_paced(exe, profile, changed, ASK_AGAIN)
    }

    /// `step_pause` is what lies between a failure and its count in
    /// [`Snapshot::steps_failed`].
    fn start_paced(exe: PathBuf, profile: &Profile, changed: impl Fn() + Send + 'static, step_pause: Duration) -> std::io::Result<Self> {
        let (input, inputs) = sync_channel(MAX_INPUTS);
        let shared = Arc::new(Mutex::new(Snapshot::new()));
        let quit = Quit::default();
        let runner = Runner {
            exe,
            dir: profile.dir().to_path_buf(),
            log: profile.log(),
            input: input.clone(),
            shared: shared.clone(),
            quit: quit.clone(),
            changed: Box::new(changed),
            now: Snapshot::new(),
            phase: Phase::Held,
            // Up to five minutes apart, and from the start again after a
            // worker that ran for ten.
            backoff: Backoff::new(Duration::from_secs(2), Duration::from_secs(300), Duration::from_secs(600)),
            starts: 0,
            next_id: 0,
            pause: false,
            looker: None,
            look_next: None,
            step_pause,
            step_failed: None,
            reaper: Reaper::default(),
        };
        let thread = std::thread::Builder::new().name("engine".into()).spawn(move || runner.run(&inputs))?;
        Ok(Self { input, shared, quit, thread: Some(thread) })
    }

    /// Ask something; false when too much is waiting, and it was not taken.
    pub fn ask(&self, command: Command) -> bool {
        self.input.try_send(Input::Command(command)).is_ok()
    }

    /// Stop the worker, then end; `within` is the time there is. This is
    /// always taken, however much is waiting, and the earliest end counts.
    pub fn quit(&self, within: Duration) {
        let until = Instant::now() + within;
        {
            let mut quit = self.quit.lock().unwrap_or_else(PoisonError::into_inner);
            *quit = Some(quit.map_or(until, |already| already.min(until)));
        }
        // The engine looks after everything it takes from the queue, so a
        // full one wakes it as well.
        let _ = self.input.try_send(Input::Quit);
    }

    pub fn snapshot(&self) -> Snapshot {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Stop the worker and wait for the engine to end, for a little more
    /// than `within` at most.
    pub fn end(&mut self, within: Duration) {
        let Some(thread) = self.thread.take() else { return };
        let until = Instant::now() + within + Duration::from_millis(500);
        self.quit(within);
        while !thread.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// What an answer is to.
#[derive(Debug)]
enum Purpose {
    Hello,
    Enrol,
    Identity,
    Read,
    ReadFor(Edit),
    Write,
    Key,
    /// Take no new job, for an update.
    Drain,
    /// Take jobs again after that.
    TakeJobs,
    /// Pause, resume, any certificate, stop: the next status says how it went.
    Plain,
}

enum Phase {
    Running(Run),
    /// Started again at this time.
    Waiting(Instant),
    /// Until someone asks.
    Held,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    Restart,
    MakeWay,
    Quit,
}

/// What a worker's silence means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quiet {
    /// Nothing changed.
    Well,
    /// Ask it how it is.
    Ask,
    /// It does not answer.
    Lost,
}

impl Quiet {
    /// `asked` is how long ago it was asked, if it was.
    fn of(silent: Duration, asked: Option<Duration>) -> Self {
        match asked {
            None if silent < ASK_AGAIN => Self::Well,
            None => Self::Ask,
            Some(asked) if asked < ANSWER => Self::Well,
            Some(_) => Self::Lost,
        }
    }
}

struct Run {
    number: u64,
    child: Child,
    /// To the thread that writes to the worker. Dropping it closes the
    /// worker's standard input once all is written.
    output: Option<SyncSender<Zeroizing<Vec<u8>>>>,
    started: Instant,
    heard: Instant,
    greeted: bool,
    /// Asked before the worker answered the first request.
    waiting: Vec<(Request, Purpose)>,
    asked: HashMap<u64, Purpose>,
    /// When it was asked how it is, if it has not spoken since.
    asked_again: Option<Instant>,
    stopping: Option<(Instant, Next)>,
    /// It runs on a folder that is not in its file yet, only to have it
    /// written there.
    repair: bool,
}

impl Run {
    fn quiet(&self) -> Quiet {
        Quiet::of(self.heard.elapsed(), self.asked_again.map(|at| at.elapsed()))
    }
}

struct Runner {
    exe: PathBuf,
    dir: PathBuf,
    log: Log,
    input: SyncSender<Input>,
    shared: Arc<Mutex<Snapshot>>,
    quit: Quit,
    changed: Box<dyn Fn() + Send>,
    now: Snapshot,
    phase: Phase,
    backoff: Backoff,
    starts: u64,
    next_id: u64,
    /// The person paused it; a worker started again is paused too.
    pause: bool,
    looker: Option<SyncSender<PathBuf>>,
    look_next: Option<PathBuf>,
    step_pause: Duration,
    /// When a step that failed is counted, while one is to be.
    step_failed: Option<Instant>,
    /// Has the workers that did not go when killed.
    reaper: Reaper,
}

impl Runner {
    fn run(mut self, inputs: &Receiver<Input>) {
        self.start(None);
        while !self.now.over {
            self.publish();
            let input = match inputs.recv_timeout(self.next_look()) {
                Ok(input) => Some(input),
                Err(RecvTimeoutError::Timeout) => None,
                // The engine holds a sender of its own.
                Err(RecvTimeoutError::Disconnected) => break,
            };
            match input {
                Some(Input::Command(command)) => self.command(command),
                Some(Input::Reply(number, reply)) => self.reply(number, *reply),
                Some(Input::Garbled(number)) if self.is_running(number) => self.log.line(format_args!("the worker sent something that is no answer")),
                Some(Input::Closed(number)) if self.is_running(number) => self.ended(LAST_STEPS),
                Some(Input::Garbled(_) | Input::Closed(_)) => {}
                Some(Input::Room(room)) => {
                    self.now.room = Some(room);
                    if let Some(next) = self.look_next.take() {
                        self.look(next);
                    }
                }
                // Looked at below, after whatever came.
                Some(Input::Quit) | None => {}
            }
            self.quit_if_told();
            self.on_time();
        }
        self.publish();
    }

    fn quit_if_told(&mut self) {
        let Some(until) = self.quit.lock().unwrap_or_else(PoisonError::into_inner).take() else { return };
        match self.phase {
            Phase::Running(_) => self.stop(until.saturating_duration_since(Instant::now()), Next::Quit),
            Phase::Waiting(_) | Phase::Held => {
                self.phase = Phase::Held;
                self.now.over = true;
            }
        }
    }

    /// Hand the window what it has not seen.
    fn publish(&mut self) {
        if let Phase::Running(run) = &self.phase {
            self.now.status = if run.stopping.is_some() {
                Status::Stopping
            } else if run.quiet() == Quiet::Lost {
                Status::Unknown
            } else {
                self.now.worker.as_ref().map_or(Status::Starting, Status::of)
            };
        }
        {
            let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
            if *shared == self.now {
                return;
            }
            *shared = self.now.clone();
        }
        (self.changed)();
    }

    /// How long nothing has to be done if nothing comes.
    fn next_look(&self) -> Duration {
        let worker = self.next_look_at_the_worker();
        self.step_failed.map_or(worker, |at| at.saturating_duration_since(Instant::now()).min(worker))
    }

    fn next_look_at_the_worker(&self) -> Duration {
        let at = match &self.phase {
            Phase::Running(run) => match run.stopping {
                Some((until, _)) => until,
                None if !run.greeted => run.started + HELLO,
                None => match run.quiet() {
                    Quiet::Well | Quiet::Ask => run.asked_again.map_or(run.heard + ASK_AGAIN, |asked| asked + ANSWER),
                    Quiet::Lost => return Duration::from_secs(3600),
                },
            },
            Phase::Waiting(at) => *at,
            Phase::Held => return Duration::from_secs(3600),
        };
        at.saturating_duration_since(Instant::now())
    }

    fn on_time(&mut self) {
        let now = Instant::now();
        if self.step_failed.take_if(|at| now >= *at).is_some() {
            self.now.steps_failed += 1;
        }
        match &mut self.phase {
            Phase::Running(run) => {
                let until = run.stopping.map(|(until, _)| until).or_else(|| (!run.greeted).then(|| run.started + HELLO));
                if until.is_some_and(|until| now >= until) {
                    self.log.line(format_args!("the worker did not {} in time", if run.stopping.is_some() { "stop" } else { "answer" }));
                    self.ended(Duration::ZERO);
                } else if run.greeted && run.stopping.is_none() && run.quiet() == Quiet::Ask {
                    run.asked_again = Some(now);
                    self.send(Request::Status, Purpose::Plain);
                }
            }
            Phase::Waiting(at) if now >= *at => self.start(None),
            Phase::Waiting(_) | Phase::Held => {}
        }
    }

    fn is_running(&self, number: u64) -> bool {
        matches!(&self.phase, Phase::Running(run) if run.number == number)
    }

    /// Start the worker, on the folder `scratch` instead of its own when
    /// that is given.
    fn start(&mut self, scratch: Option<&str>) {
        self.now.status = Status::Starting;
        self.now.worker = None;
        self.now.restart_needed = false;
        self.starts += 1;
        let number = self.starts;
        let mut args = vec!["--config".into(), self.dir.join(WORKER_FILE).into_os_string(), "--control-stdio".into()];
        if let Some(folder) = scratch {
            args.extend(["--scratch".into(), folder.into()]);
        }
        let program = Program { exe: self.exe.clone(), args, dir: self.dir.clone() };
        let started = Child::start(&program, &self.reaper).and_then(|(child, Pipes { input, output })| {
            let to_worker = write_to(input)?;
            read_from(output, number, self.input.clone())?;
            Ok((child, to_worker))
        });
        let (child, to_worker) = match started {
            Ok(both) => both,
            Err(error) => {
                self.log.line(format_args!("the worker did not start: {error}"));
                match error {
                    StartError::Missing => self.hold(Ending::Missing),
                    StartError::Denied => self.hold(Ending::Blocked),
                    StartError::Os(_) => self.wait(Duration::ZERO, false),
                }
                return;
            }
        };
        let now = Instant::now();
        self.phase = Phase::Running(Run {
            number,
            child,
            output: Some(to_worker),
            started: now,
            heard: now,
            greeted: false,
            waiting: Vec::new(),
            asked: HashMap::new(),
            asked_again: None,
            stopping: None,
            repair: scratch.is_some(),
        });
        self.send(Request::Hello { protocol: CONTROL_PROTOCOL }, Purpose::Hello);
    }

    fn hold(&mut self, why: Ending) {
        self.phase = Phase::Held;
        self.now.status = Status::Stopped(why);
    }

    fn wait(&mut self, ran: Duration, in_use: bool) {
        let wait = self.backoff.after(ran);
        self.phase = Phase::Waiting(Instant::now() + wait);
        self.now.status = if in_use { Status::ScratchInUse } else { Status::Restarting { ends: self.backoff.count() } };
    }

    /// The worker ended or has to: give it `wait`, reap it, and go on.
    fn ended(&mut self, wait: Duration) {
        let Phase::Running(mut run) = std::mem::replace(&mut self.phase, Phase::Held) else { return };
        run.output = None;
        let end = run.child.end(wait);
        let ran = run.started.elapsed();
        self.now.worker = None;
        for purpose in run.waiting.into_iter().map(|(_, p)| p).chain(run.asked.into_values()) {
            self.failed(&purpose, Failure::NoWorker);
        }
        if let Some((_, next)) = run.stopping {
            self.log.line(format_args!("the worker stopped: {end:?}"));
            match next {
                Next::Quit => self.now.over = true,
                Next::Restart => self.start(None),
                Next::MakeWay => self.now.status = Status::Updating,
            }
            return;
        }
        self.log.line(format_args!("the worker ended by itself: {end:?}"));
        let last = run.child.last_words();
        if !last.is_empty() {
            self.log.line(format_args!("its last words:\n{last}"));
        }
        let code = match end {
            End::Code(code) => Some(code),
            End::Signal | End::Killed | End::Stuck => None,
        };
        match Follow::after(code) {
            Follow::Again => self.wait(ran, false),
            Follow::AgainInUse => self.wait(ran, true),
            Follow::Hold(why) => self.hold(why),
        }
    }

    fn stop(&mut self, within: Duration, next: Next) {
        let Phase::Running(run) = &mut self.phase else { return };
        let until = Instant::now() + within;
        if let Some((already, then)) = &mut run.stopping {
            // Quitting wins over anything after it, and an earlier end over a
            // later.
            *already = until.min(*already);
            if *then != Next::Quit {
                *then = next;
            }
            return;
        }
        run.stopping = Some((until, next));
        if run.greeted {
            self.send(Request::Stop, Purpose::Plain);
        }
        // Its standard input closes after that, which says the same.
        if let Phase::Running(run) = &mut self.phase {
            run.output = None;
        }
    }

    fn command(&mut self, command: Command) {
        if self.now.status == Status::Updating {
            // These would start a worker, while its program is replaced.
            let purpose = match &command {
                Command::Enrol(..) => Some(Purpose::Enrol),
                Command::Identity => Some(Purpose::Identity),
                Command::Save(_) => Some(Purpose::Write),
                Command::MakemkvKey(_) => Some(Purpose::Key),
                Command::AnyCertificate | Command::Pause(_) | Command::Look(_) | Command::Restart | Command::Drain | Command::TakeJobs | Command::MakeWay => {
                    None
                }
            };
            if let Some(purpose) = purpose {
                return self.failed(&purpose, Failure::NoWorker);
            }
        }
        match command {
            Command::Enrol(enrolment, certificate) => {
                self.now.enrol = Outcome::Busy;
                self.have_worker();
                self.send(Request::Enrol { enrolment, certificate }, Purpose::Enrol);
            }
            // Asked only of a worker that says what stops it.
            Command::AnyCertificate => {
                if let Phase::Running(_) = self.phase {
                    self.send(Request::AnyCertificate, Purpose::Plain);
                }
            }
            Command::Identity => {
                self.have_worker();
                self.send(Request::Identity, Purpose::Identity);
            }
            Command::Pause(pause) => {
                self.pause = pause;
                if let Phase::Running(_) = self.phase {
                    self.send(if pause { Request::Pause } else { Request::Resume }, Purpose::Plain);
                }
            }
            Command::Save(edit) => {
                self.now.save = Outcome::Busy;
                if !matches!(self.phase, Phase::Running(_)) {
                    // It may not run because of the folder being replaced
                    // here, and only a running one writes its file.
                    let folder = Some(edit.scratch()).filter(|s| !s.is_empty()).map(str::to_string);
                    self.start(folder.as_deref());
                }
                self.send(Request::ReadConfig, Purpose::ReadFor(edit));
            }
            Command::MakemkvKey(key) => {
                self.now.key = Outcome::Busy;
                self.have_worker();
                self.send(Request::MakemkvKey { key }, Purpose::Key);
            }
            Command::Look(folder) => self.look(folder),
            Command::Restart => match self.phase {
                Phase::Running(_) => self.stop(STOP, Next::Restart),
                Phase::Waiting(_) | Phase::Held => {
                    self.backoff.clear();
                    self.start(None);
                }
            },
            Command::Drain => self.send(Request::Drain, Purpose::Drain),
            // Resuming would end a pause too, and a paused worker takes no
            // job either way; the end of its pause ends the drain.
            Command::TakeJobs if self.now.paused() => {}
            Command::TakeJobs => self.send(Request::Resume, Purpose::TakeJobs),
            Command::MakeWay => match self.phase {
                Phase::Running(_) => self.stop(STOP, Next::MakeWay),
                Phase::Waiting(_) | Phase::Held => {
                    self.phase = Phase::Held;
                    self.now.status = Status::Updating;
                }
            },
        }
    }

    fn have_worker(&mut self) {
        if !matches!(self.phase, Phase::Running(_)) {
            self.start(None);
        }
    }

    /// Send a request now or, before the worker answered the first one, then.
    fn send(&mut self, request: Request, purpose: Purpose) {
        let Phase::Running(run) = &mut self.phase else { return self.failed(&purpose, Failure::NoWorker) };
        if run.waiting.len() + run.asked.len() >= MAX_REQUESTS {
            return self.failed(&purpose, Failure::NoWorker);
        }
        if !run.greeted && !matches!(purpose, Purpose::Hello) {
            run.waiting.push((request, purpose));
            return;
        }
        self.next_id += 1;
        let id = self.next_id;
        let sent = match (encode_request(id, &request), &run.output) {
            (Ok(frame), Some(output)) => output.try_send(frame).is_ok(),
            _ => false,
        };
        if sent {
            run.asked.insert(id, purpose);
        } else {
            self.failed(&purpose, Failure::NoWorker);
        }
    }

    fn failed(&mut self, purpose: &Purpose, why: Failure) {
        match purpose {
            Purpose::Enrol => {
                self.now.enrol = Outcome::Failed(why);
                self.now.not_enrolled += 1;
            }
            Purpose::Identity => self.identified(Err(why)),
            Purpose::ReadFor(_) | Purpose::Write => self.now.save = Outcome::Failed(why),
            Purpose::Key => self.now.key = Outcome::Failed(why),
            Purpose::Drain | Purpose::TakeJobs => {
                let at = Instant::now() + self.step_pause;
                self.step_failed.get_or_insert(at);
            }
            Purpose::Hello | Purpose::Read | Purpose::Plain => {}
        }
    }

    fn identified(&mut self, key: Result<[u8; 32], Failure>) {
        self.now.identity = Some(key);
        self.now.identified += 1;
    }

    fn reply(&mut self, number: u64, reply: Reply) {
        let Phase::Running(run) = &mut self.phase else { return };
        if run.number != number {
            return;
        }
        run.heard = Instant::now();
        run.asked_again = None;
        let purpose = reply.id.and_then(|id| run.asked.remove(&id));
        // On the folder it was started with, a repair is over whichever way
        // the writing went.
        let repaired = run.repair && matches!(purpose, Some(Purpose::Write | Purpose::ReadFor(_)));
        match (reply.message, purpose) {
            (Message::Status { status }, _) => self.now.worker = Some(*status),
            (Message::Hello { worker_version, .. }, Some(Purpose::Hello)) => {
                run.greeted = true;
                let waiting = std::mem::take(&mut run.waiting);
                self.now.worker_version = Some(worker_version);
                if self.pause {
                    self.send(Request::Pause, Purpose::Plain);
                }
                self.send(Request::ReadConfig, Purpose::Read);
                for (request, purpose) in waiting {
                    self.send(request, purpose);
                }
                return;
            }
            (Message::Config { settings }, Some(Purpose::ReadFor(edit))) => {
                let mut settings = settings;
                edit.apply(&mut settings, &self.dir);
                self.send(Request::WriteConfig { settings }, Purpose::Write);
                return;
            }
            (Message::Config { settings }, _) => {
                let folder = settings.scratch_path.as_ref().map(|p| self.dir.join(p));
                self.now.settings = Some(*settings);
                self.now.settings_read += 1;
                if let Some(folder) = folder {
                    self.look(folder);
                }
            }
            (Message::ConfigWritten { changed }, _) => {
                self.now.save = Outcome::Done;
                self.now.saved += 1;
                self.now.restart_needed |= changed.iter().any(|c| match c.takes_effect {
                    TakesEffect::NextStart | TakesEffect::Unknown => true,
                    TakesEffect::Now | TakesEffect::FlagWins => false,
                });
                self.send(Request::ReadConfig, Purpose::Read);
            }
            (Message::Done, Some(Purpose::Enrol)) => {
                self.now.enrol = Outcome::Done;
                self.now.enrolled += 1;
            }
            (Message::Identity { key }, Some(Purpose::Identity)) => self.identified(key_of(&key).ok_or(Failure::Unexpected)),
            (Message::Done, Some(Purpose::Key)) => self.now.key = Outcome::Done,
            (Message::Refused { refusal }, Some(Purpose::Hello)) => {
                let fits = !matches!(refusal.code, RefusalCode::ProtocolUnsupported | RefusalCode::UnknownRequest | RefusalCode::Malformed);
                self.log.line(format_args!("the worker refused this app: {:?}", refusal.code));
                self.ended(Duration::from_secs(1));
                if !fits {
                    self.phase = Phase::Held;
                    self.now.status = Status::Incompatible;
                }
                return;
            }
            (Message::Refused { refusal }, purpose) => {
                self.log.line(format_args!("the worker refused a request: {:?}", refusal.code));
                if let Some(purpose) = purpose {
                    self.failed(&purpose, Failure::Refused(Box::new(refusal)));
                }
            }
            (
                Message::Done,
                None | Some(Purpose::Hello | Purpose::Read | Purpose::ReadFor(_) | Purpose::Write | Purpose::Drain | Purpose::TakeJobs | Purpose::Plain),
            ) => {}
            (Message::Done, Some(Purpose::Identity)) => self.identified(Err(Failure::Unexpected)),
            (Message::Hello { .. } | Message::Identity { .. } | Message::Unknown, purpose) => {
                if let Some(purpose) = purpose {
                    self.failed(&purpose, Failure::Unexpected);
                }
            }
        }
        if repaired {
            self.stop(STOP, Next::Restart);
        }
    }

    /// Ask for the room of `folder`, one folder at a time: a network share
    /// may take long to say.
    fn look(&mut self, folder: PathBuf) {
        if self.looker.is_none() {
            let (sender, folders) = sync_channel::<PathBuf>(1);
            let input = self.input.clone();
            let looker = std::thread::Builder::new().name("free-space".into()).spawn(move || {
                while let Ok(folder) = folders.recv() {
                    let free = files::free_space(&folder).ok();
                    if input.send(Input::Room(Room { folder, free })).is_err() {
                        break;
                    }
                }
            });
            self.looker = looker.is_ok().then_some(sender);
        }
        if let Some(looker) = &self.looker
            && let Err(TrySendError::Full(folder)) = looker.try_send(folder)
        {
            self.look_next = Some(folder);
        }
    }
}

/// The thread that writes to the worker; it ends when its sender is dropped
/// or the worker's end is closed.
fn write_to(mut input: impl Write + Send + 'static) -> std::io::Result<SyncSender<Zeroizing<Vec<u8>>>> {
    let (sender, frames) = sync_channel::<Zeroizing<Vec<u8>>>(MAX_REQUESTS);
    std::thread::Builder::new().name("to-worker".into()).spawn(move || {
        while let Ok(frame) = frames.recv() {
            if input.write_all(&frame).and_then(|()| input.flush()).is_err() {
                break;
            }
        }
    })?;
    Ok(sender)
}

/// The thread that reads from the worker; it ends with the worker's output.
fn read_from(mut output: impl Read + Send + 'static, number: u64, to: SyncSender<Input>) -> std::io::Result<()> {
    std::thread::Builder::new().name("from-worker".into()).spawn(move || {
        let mut frames = FrameReader::default();
        let mut buffer = vec![0u8; 16 << 10];
        'read: loop {
            let got = match output.read(&mut buffer) {
                Ok(0) => break,
                Ok(got) => got,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let mut rest = buffer.get(..got).unwrap_or_default();
            while let Some(frame) = frames.next(&mut rest) {
                let input = match frame {
                    Frame::Body(body) => decode_reply(&body).map_or(Input::Garbled(number), |reply| Input::Reply(number, Box::new(reply))),
                    Frame::TooLarge(_) => Input::Garbled(number),
                };
                if to.send(input).is_err() {
                    break 'read;
                }
            }
        }
        let _ = to.send(Input::Closed(number));
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_silent_worker_is_asked_before_it_is_thought_lost() {
        assert_eq!(Quiet::of(Duration::ZERO, None), Quiet::Well);
        assert_eq!(Quiet::of(ASK_AGAIN, None), Quiet::Ask);
        // This computer slept: it is asked first, and has its time then too.
        assert_eq!(Quiet::of(ANSWER * 100, None), Quiet::Ask);
        assert_eq!(Quiet::of(ANSWER * 100, Some(Duration::ZERO)), Quiet::Well);
        assert_eq!(Quiet::of(ANSWER * 100, Some(ANSWER)), Quiet::Lost);
    }

    #[test]
    fn a_change_keeps_what_the_window_does_not_show() {
        let dir = Path::new(if cfg!(windows) { r"C:\app" } else { "/app" });
        let file = ConfigSettings {
            state: Some("state".into()),
            scratch_path: Some("scratch".into()),
            cache_mib: Some(7),
            hardware_only: Some(true),
            optical_drives: Some(vec!["one".into()]),
            ..ConfigSettings::default()
        };
        let mut shown = Shown::of(&file, dir);
        assert_eq!(Path::new(&shown.scratch), dir.join("scratch"));

        let mut same = file.clone();
        Edit::All(Box::new(shown.clone())).apply(&mut same, dir);
        assert_eq!(same, file, "nothing changed");

        // A choice is written as it was made, and only once one was.
        for choice in [Some(true), Some(false)] {
            let mut chosen = file.clone();
            Edit::All(Box::new(Shown { optical: choice, ..shown.clone() })).apply(&mut chosen, dir);
            assert_eq!(chosen, ConfigSettings { optical_enabled: choice, ..file.clone() });
            assert_eq!(Shown::of(&chosen, dir).optical, choice);
        }

        shown.name = " box ".into();
        shown.hardware_only = false;
        shown.drives = vec![String::new(), " ".into()];
        shown.floor_gib = Some(5);
        let mut changed = file.clone();
        Edit::All(Box::new(shown)).apply(&mut changed, dir);
        let wanted = ConfigSettings { name: Some("box".into()), hardware_only: Some(false), optical_drives: None, scratch_floor_gib: Some(5), ..file.clone() };
        assert_eq!(changed, wanted);

        let mut moved = file.clone();
        Edit::Scratch("elsewhere".into()).apply(&mut moved, dir);
        assert_eq!(moved, ConfigSettings { scratch_path: Some("elsewhere".into()), ..file });
    }
}

/// The engine against a worker played by a script.
#[cfg(all(test, unix))]
mod run_tests {
    use super::*;
    use scryer_transcode_link::exit::ExitReason;
    use std::os::unix::fs::PermissionsExt;

    /// A failure bound only.
    const LIMIT: Duration = Duration::from_secs(120);

    struct Rig {
        dir: PathBuf,
        engine: Engine,
        woken: Receiver<()>,
    }

    impl Rig {
        fn new(name: &str, script: &str) -> Self {
            Self::paced(name, script, ASK_AGAIN)
        }

        fn paced(name: &str, script: &str, step_pause: Duration) -> Self {
            let dir = std::env::temp_dir().join(format!("tray-engine-{name}-{}", std::process::id()));
            let profile = Profile::find(Some(dir.clone())).unwrap();
            profile.prepare().unwrap();
            let exe = dir.join("worker");
            std::fs::write(&exe, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
            let (wake, woken) = sync_channel(1);
            let changed = move || {
                let _ = wake.try_send(());
            };
            let engine = Engine::start_paced(exe, &profile, changed, step_pause).unwrap();
            Self { dir, engine, woken }
        }

        /// Wait for a snapshot that `is` it.
        fn until(&self, is: impl Fn(&Snapshot) -> bool) -> Snapshot {
            loop {
                let now = self.engine.snapshot();
                if is(&now) {
                    return now;
                }
                self.woken.recv_timeout(LIMIT).unwrap_or_else(|_| panic!("never came: {now:?}"));
            }
        }

        fn end(mut self) {
            self.engine.end(LIMIT);
            assert!(self.engine.snapshot().over);
            std::fs::remove_dir_all(&self.dir).unwrap();
        }
    }

    #[test]
    fn a_worker_that_cannot_run_is_held_with_its_reason_until_asked() {
        let rig = Rig::new("held", "echo x >> starts; echo 'no such folder' >&2; exit 4");
        let held = Status::Stopped(Ending::Reason(ExitReason::ScratchUnusable));
        rig.until(|s| s.status == held);
        let log = std::fs::read_to_string(rig.dir.join("state/logs/tray.log")).unwrap();
        assert!(log.contains("no such folder"), "{log}");
        // A setting cannot be written without a worker, and says so.
        assert!(rig.engine.ask(Command::Save(Edit::Scratch("/elsewhere".into()))));
        rig.until(|s| s.save == Outcome::Failed(Failure::NoWorker) && s.status == held);
        assert_eq!(std::fs::read_to_string(rig.dir.join("starts")).unwrap().lines().count(), 2);
        rig.end();
    }

    #[test]
    fn a_worker_that_ends_by_itself_is_started_again() {
        let rig = Rig::new("again", "if [ -e second ]; then exec cat > /dev/null; fi; : > second; exit 1");
        rig.until(|s| s.status == Status::Restarting { ends: 1 });
        rig.until(|s| s.status == Status::Starting);
        rig.end();
    }

    #[test]
    fn a_worker_that_makes_way_starts_again_only_when_asked() {
        let rig = Rig::new("way", "echo x >> starts; exec cat > /dev/null");
        let starts = || std::fs::read_to_string(rig.dir.join("starts")).map_or(0, |s| s.lines().count());
        assert!(rig.engine.ask(Command::MakeWay));
        rig.until(|s| s.status == Status::Updating);
        // Nothing starts it meanwhile.
        assert!(rig.engine.ask(Command::Save(Edit::Scratch("/elsewhere".into()))));
        rig.until(|s| s.save == Outcome::Failed(Failure::NoWorker) && s.status == Status::Updating);
        assert_eq!(starts(), 1);
        assert!(rig.engine.ask(Command::Restart));
        rig.until(|s| s.status == Status::Starting);
        rig.end();
    }

    fn length(id: u64, request: Request) -> usize {
        encode_request(id, &request).unwrap().len()
    }

    /// Script that reads exactly what is asked, then answers `id`.
    fn answer(read: usize, id: u64, message: Message) -> String {
        let reply = scryer_transcode_link::control::encode_reply(&Reply { id: Some(id), message }).unwrap();
        let octal: String = reply.iter().map(|b| format!("\\{b:03o}")).collect();
        format!("dd bs=1 count={read} > /dev/null 2>&1; printf '{octal}'")
    }

    /// Script that answers the first request.
    fn hello() -> String {
        let message = Message::Hello { protocol: CONTROL_PROTOCOL, speaks: 1, worker_version: Semver::this_build() };
        answer(length(1, Request::Hello { protocol: CONTROL_PROTOCOL }), 1, message)
    }

    fn refused() -> Message {
        Message::Refused { refusal: RefusalCode::UnknownRequest.into() }
    }

    /// What the worker did not do for an update is counted, whichever of the
    /// two it was.
    #[test]
    fn a_step_of_an_update_the_worker_refuses_is_counted() {
        let drain = answer(length(2, Request::ReadConfig) + length(3, Request::Drain), 3, refused());
        let take_jobs = answer(length(4, Request::Resume), 4, refused());
        // Nothing comes after the refusal, so the engine wakes for the count.
        let rig = Rig::paced("steps", &format!("{}; {drain}; {take_jobs}; exec cat > /dev/null", hello()), Duration::from_millis(1));
        assert!(rig.engine.ask(Command::Drain));
        rig.until(|s| s.steps_failed == 1);
        assert!(rig.engine.ask(Command::TakeJobs));
        rig.until(|s| s.steps_failed == 2);
        rig.end();
    }

    #[test]
    fn a_refused_step_is_counted_only_after_a_pause() {
        let drain = answer(length(2, Request::ReadConfig) + length(3, Request::Drain), 3, refused());
        let identity = answer(length(4, Request::Identity), 4, refused());
        let rig = Rig::paced("steps-pause", &format!("{}; {drain}; {identity}; exec cat > /dev/null", hello()), Duration::from_secs(3600));
        assert!(rig.engine.ask(Command::Drain));
        assert!(rig.engine.ask(Command::Identity));
        // The answer after the refusal is in.
        assert_eq!(rig.until(|s| s.identified == 1).steps_failed, 0);
        rig.end();
    }

    /// The choice goes to the worker, which keeps it: with an enrolment, or
    /// for the one it has.
    #[test]
    fn the_worker_is_told_to_take_any_certificate() {
        let enrol = Request::Enrol { enrolment: SecretText::new("synthetic".into()), certificate: CoreCertificate::Any };
        let first = [encode_request(2, &Request::ReadConfig).unwrap(), encode_request(3, &enrol).unwrap()].iter().flat_map(|b| b.to_vec()).collect::<Vec<u8>>();
        let second = encode_request(4, &Request::AnyCertificate).unwrap();
        let kept = |read: usize, file: &str, id, message| answer(read, id, message).replacen("> /dev/null 2>&1", &format!("> {file} 2> /dev/null"), 1);
        let ready = Message::Status { status: Box::new(crate::status::tests::worker(scryer_transcode_link::control::WorkerState::Ready)) };
        let script = format!("{}; {}; {}; exec cat > /dev/null", hello(), kept(first.len(), "first", 3, Message::Done), kept(second.len(), "second", 4, ready));
        let rig = Rig::new("certificate", &script);
        assert!(rig.engine.ask(Command::Enrol(SecretText::new("synthetic".into()), CoreCertificate::Any)));
        rig.until(|s| s.enrolled == 1);
        assert!(rig.engine.ask(Command::AnyCertificate));
        rig.until(|s| s.status == Status::Ready);
        assert_eq!(std::fs::read(rig.dir.join("first")).unwrap(), first.as_slice());
        assert_eq!(std::fs::read(rig.dir.join("second")).unwrap(), second.as_slice());
        rig.end();
    }

    /// Quitting is taken however much waits, and ends the engine.
    #[test]
    fn quitting_is_taken_when_too_much_is_waiting() {
        let dir = std::env::temp_dir().join(format!("tray-engine-full-{}", std::process::id()));
        let profile = Profile::find(Some(dir.clone())).unwrap();
        profile.prepare().unwrap();
        let (wake, woken) = sync_channel(1);
        let (gate, shut) = sync_channel::<()>(0);
        // The engine stands still in its first change until the gate opens.
        let mut engine = Engine::start(dir.join("not-there"), &profile, move || {
            let _ = shut.recv();
            let _ = wake.try_send(());
        })
        .unwrap();
        while engine.ask(Command::Pause(true)) {}
        engine.quit(LIMIT);
        assert!(!engine.ask(Command::Pause(true)), "the queue is still full");
        drop(gate);
        while !engine.snapshot().over {
            woken.recv_timeout(LIMIT).unwrap();
        }
        engine.end(LIMIT);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_worker_that_does_not_know_a_request_says_so() {
        let asked = length(2, Request::ReadConfig) + length(3, Request::Identity);
        let rig = Rig::new("older", &format!("{}; {}; exec cat > /dev/null", hello(), answer(asked, 3, refused())));
        assert!(rig.engine.ask(Command::Identity));
        let now = rig.until(|s| s.identified == 1);
        assert!(matches!(now.identity, Some(Err(Failure::Refused(refusal))) if refusal.code == RefusalCode::UnknownRequest));
        rig.end();
    }

    #[test]
    fn a_missing_worker_is_told() {
        let dir = std::env::temp_dir().join(format!("tray-engine-missing-{}", std::process::id()));
        let profile = Profile::find(Some(dir.clone())).unwrap();
        profile.prepare().unwrap();
        let (wake, woken) = sync_channel(1);
        let mut engine = Engine::start(dir.join("not-there"), &profile, move || {
            let _ = wake.try_send(());
        })
        .unwrap();
        while engine.snapshot().status != Status::Stopped(Ending::Missing) {
            woken.recv_timeout(LIMIT).unwrap();
        }
        engine.end(LIMIT);
        assert!(engine.snapshot().over);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
