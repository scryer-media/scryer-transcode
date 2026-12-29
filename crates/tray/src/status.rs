//! What the app says the worker is doing: one closed state, from what the
//! worker reports while it runs and from how it ended when it does not, and
//! the one table that turns it, and every refusal, into words.

use scryer_transcode_link::ErrorKind;
use scryer_transcode_link::checkin::{DriveState, ProblemCode};
use scryer_transcode_link::control::{ConfigKey, LinkCause, Refusal, RefusalCode, WorkerState, WorkerStatus};
use scryer_transcode_link::exit::ExitReason;
use serde::Serialize;

use crate::words::{Words, fill};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Started, or about to be; it has not said more yet.
    Starting,
    /// It looks at what this machine can encode.
    Probing,
    /// No Scryer has approved it.
    NotConnected,
    Connecting {
        address: Option<String>,
        error: Option<LinkCause>,
    },
    Ready,
    Working {
        jobs: u32,
    },
    /// Why Scryer is not reached, if it is not.
    Paused(Option<LinkCause>),
    Draining,
    Drained,
    Attention(Attention),
    /// Scryer decided against it; it has to be approved again.
    Refused(Option<LinkCause>),
    Stopping,
    /// It ended and is not started again by itself.
    Stopped(Ending),
    /// It ended by itself and is started again shortly.
    Restarting {
        ends: u32,
    },
    /// Another worker holds its folder; it is tried again.
    ScratchInUse,
    /// Stopped for the app to be replaced.
    Updating,
    /// It speaks no control protocol this app does.
    Incompatible,
    /// It says something this app does not know, or nothing any more.
    Unknown,
}

/// Why someone has to look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attention {
    Problem(ProblemCode),
    /// The system does not let the worker read the disc.
    DriveDenied,
    Drive,
    /// It does not say what.
    Unsaid,
}

/// Why the worker is not started again by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    Reason(ExitReason),
    /// Its program is not there.
    Missing,
    /// The system does not let it run.
    Blocked,
}

/// What a worker that ended by itself is met with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Follow {
    /// Start it again, later each time.
    Again,
    /// The same, and say why.
    AgainInUse,
    /// Starting it again changes nothing until someone does.
    Hold(Ending),
}

impl Follow {
    /// `code` is its exit code, `None` when it has none.
    pub fn after(code: Option<i32>) -> Self {
        let Some(reason) = code.and_then(ExitReason::from_code) else { return Self::Again };
        match reason {
            // Nobody asked it to end.
            ExitReason::Ended | ExitReason::Failure => Self::Again,
            ExitReason::ScratchLocked => Self::AgainInUse,
            ExitReason::Usage
            | ExitReason::StateUnusable
            | ExitReason::ScratchUnusable
            | ExitReason::NotEnrolled
            | ExitReason::Refused
            | ExitReason::CoreNotTrusted => Self::Hold(Ending::Reason(reason)),
        }
    }
}

/// How the state looks beside its words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    Good,
    Busy,
    /// It waits for the person, and nothing is wrong.
    Asks,
    Trouble,
    Quiet,
}

/// The state in words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Said {
    pub text: String,
    pub detail: Option<String>,
    pub tone: Tone,
}

impl Status {
    pub fn of(worker: &WorkerStatus) -> Self {
        match worker.state {
            WorkerState::Stopping => Self::Stopping,
            WorkerState::Draining => Self::Draining,
            WorkerState::Drained => Self::Drained,
            WorkerState::Starting => Self::Starting,
            WorkerState::Probing => Self::Probing,
            WorkerState::Refused => Self::Refused(worker.link_error),
            WorkerState::NotEnrolled => Self::NotConnected,
            WorkerState::Paused => Self::Paused(worker.link_error.filter(|_| !worker.connected)),
            WorkerState::Connecting => Self::Connecting { address: worker.core.as_ref().map(|c| c.address.clone()), error: worker.link_error },
            WorkerState::NeedsAttention => Self::Attention(Attention::of(worker)),
            WorkerState::Working => Self::Working { jobs: worker.jobs },
            WorkerState::Ready => Self::Ready,
            WorkerState::Unknown => Self::Unknown,
        }
    }

    /// The worker goes on trying, and only the certificate stops it.
    pub fn untrusted(&self) -> bool {
        match self {
            Self::Connecting { error, .. } | Self::Paused(error) => untrusted(*error),
            Self::Starting
            | Self::Probing
            | Self::NotConnected
            | Self::Ready
            | Self::Working { .. }
            | Self::Draining
            | Self::Drained
            | Self::Attention(_)
            | Self::Refused(_)
            | Self::Stopping
            | Self::Stopped(_)
            | Self::Restarting { .. }
            | Self::ScratchInUse
            | Self::Updating
            | Self::Incompatible
            | Self::Unknown => false,
        }
    }

    pub fn said(&self, w: &Words) -> Said {
        let say = |tone, text: &str, detail: Option<String>| Said { text: text.to_string(), detail, tone };
        match self {
            Self::Starting => say(Tone::Busy, &w.starting, None),
            Self::Probing => say(Tone::Busy, &w.probing, None),
            Self::NotConnected => say(Tone::Asks, &w.not_connected, None),
            Self::Connecting { address, error } => {
                let text = address.as_ref().map_or_else(|| w.connecting.clone(), |a| fill(&w.connecting_to, "address", a));
                say(if error.is_some() { Tone::Trouble } else { Tone::Busy }, &text, error.map(|e| link(e, w)))
            }
            Self::Ready => say(Tone::Good, &w.ready, None),
            Self::Working { jobs } => say(Tone::Good, &fill(&w.working, "count", &jobs.to_string()), None),
            Self::Paused(error) => say(Tone::Quiet, &w.paused, error.map(|e| link(e, w))),
            Self::Draining => say(Tone::Busy, &w.draining, None),
            Self::Drained => say(Tone::Quiet, &w.drained, None),
            Self::Attention(what) => say(Tone::Trouble, &w.attention, what.said(w)),
            Self::Refused(why) => say(Tone::Trouble, &w.refused, why.map(|e| link(e, w))),
            Self::Stopping => say(Tone::Busy, &w.stopping, None),
            Self::Stopped(why) => say(Tone::Trouble, &w.stopped, Some(why.said(w))),
            Self::Restarting { ends } => say(Tone::Trouble, &fill(&w.crashed, "count", &ends.to_string()), None),
            Self::ScratchInUse => say(Tone::Trouble, &w.stopped, Some(w.scratch_in_use.clone())),
            Self::Updating => say(Tone::Busy, &w.installing, None),
            Self::Incompatible => say(Tone::Trouble, &w.stopped, Some(w.incompatible.clone())),
            Self::Unknown => say(Tone::Trouble, &w.unknown, None),
        }
    }
}

impl Attention {
    fn of(worker: &WorkerStatus) -> Self {
        let a_state = |p: &&ProblemCode| !matches!(p, ProblemCode::Probing | ProblemCode::Paused);
        if let Some(problem) = worker.problems.iter().find(a_state) {
            return Self::Problem(problem.clone());
        }
        let mut said = Self::Unsaid;
        for drive in worker.optical.iter().flat_map(|o| &o.drives) {
            match drive.state {
                // Someone can allow it, so it goes before the others.
                DriveState::PermissionDenied => return Self::DriveDenied,
                DriveState::Unavailable | DriveState::Faulted => said = Self::Drive,
                DriveState::Empty | DriveState::Loading | DriveState::Ready | DriveState::Reading | DriveState::Unknown => {}
            }
        }
        said
    }

    fn said(&self, w: &Words) -> Option<String> {
        let text = match self {
            Self::Problem(problem) => match problem {
                ProblemCode::ScratchNotWritable => &w.scratch_not_writable,
                ProblemCode::ScratchBelowFloor => &w.scratch_low,
                ProblemCode::ScratchGroupWritable => &w.scratch_group,
                ProblemCode::FfmpegMissing => &w.ffmpeg_missing,
                ProblemCode::FfmpegTooOld => &w.ffmpeg_old,
                ProblemCode::NoUsableEncoder => &w.no_encoder,
                ProblemCode::HardwareOnlyWithoutHardware => &w.no_hardware,
                ProblemCode::ClockSkew => &w.clock,
                ProblemCode::SourceGuardUnavailable => &w.source_guard,
                ProblemCode::Probing => &w.probing,
                ProblemCode::Paused => &w.paused,
                ProblemCode::Other(code) => return Some(fill(&w.problem, "code", code)),
            },
            Self::DriveDenied => return Some(drive_denied(w).to_string()),
            Self::Drive => &w.drive_trouble,
            Self::Unsaid => return None,
        };
        Some(text.clone())
    }
}

/// That a disc may not be read here, and where to allow it.
pub fn drive_denied(w: &Words) -> &str {
    drive_denied_on(cfg!(target_os = "macos"), w)
}

/// Only macOS asks the person, and keeps their answer in its settings;
/// elsewhere the account's own rights decide.
fn drive_denied_on(macos: bool, w: &Words) -> &str {
    if macos { &w.drive_not_allowed } else { &w.drive_no_rights }
}

impl Ending {
    fn said(self, w: &Words) -> String {
        let text = match self {
            Self::Missing => &w.worker_missing,
            Self::Blocked => &w.worker_blocked,
            Self::Reason(reason) => match reason {
                ExitReason::Usage => &w.settings_broken,
                ExitReason::StateUnusable => &w.data_folder,
                ExitReason::ScratchUnusable => &w.scratch_unusable,
                ExitReason::ScratchLocked => &w.scratch_in_use,
                ExitReason::NotEnrolled => &w.not_connected,
                ExitReason::Refused => &w.removed,
                ExitReason::CoreNotTrusted => &w.not_expected,
                ExitReason::Ended | ExitReason::Failure => return fill(&w.ended_with, "code", &reason.code().to_string()),
            },
        };
        text.clone()
    }
}

/// Whether the certificate of Scryer's address is why it was not reached.
fn untrusted(cause: Option<LinkCause>) -> bool {
    cause == Some(LinkCause::Known(ErrorKind::TlsCertificate))
}

/// Why Scryer was not reached, or what it said.
pub fn link(cause: LinkCause, w: &Words) -> String {
    let kind = match cause {
        LinkCause::Known(kind) => kind,
        LinkCause::Unknown => return w.unreachable.clone(),
    };
    let text = match kind {
        ErrorKind::TokenUsed | ErrorKind::TokenExpired | ErrorKind::TokenUnknown => &w.approval_lapsed,
        ErrorKind::WorkerRevoked | ErrorKind::WorkerUnknown => &w.removed,
        ErrorKind::CoreFingerprint | ErrorKind::CoreKeyChanged | ErrorKind::Signature => &w.not_expected,
        ErrorKind::ProtocolTooOld => &w.app_too_old,
        ErrorKind::ProtocolTooNew => &w.scryer_too_old,
        ErrorKind::Busy => &w.scryer_busy,
        ErrorKind::TlsCertificate => &w.untrusted,
        ErrorKind::Timeout | ErrorKind::Io => &w.unreachable,
        // The rest are faults of the conversation; so is any added later.
        _ => return fill(&w.link_failed, "code", kind.code()),
    };
    text.clone()
}

/// Why something asked in the window was not done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    Refused(Box<Refusal>),
    /// The worker ended, or took no more requests, before it answered.
    NoWorker,
    /// It answered with something this app does not know.
    Unexpected,
}

impl Failure {
    /// The worker did not enrol because of the certificate.
    pub fn untrusted(&self) -> bool {
        match self {
            Self::Refused(refusal) => refusal.code == RefusalCode::EnrolmentFailed && untrusted(refusal.link),
            Self::NoWorker | Self::Unexpected => false,
        }
    }

    pub fn said(&self, w: &Words) -> String {
        let refusal = match self {
            Self::Refused(refusal) => refusal,
            Self::NoWorker => return w.no_worker.clone(),
            Self::Unexpected => return w.incompatible.clone(),
        };
        let text = match refusal.code {
            RefusalCode::EnrolmentMalformed => &w.approval_lapsed,
            RefusalCode::EnrolmentFailed => return refusal.link.map_or_else(|| w.unreachable.clone(), |e| link(e, w)),
            RefusalCode::EnrolmentUnderWay => &w.enrolling_already,
            RefusalCode::JobsHeld => &w.job_running,
            RefusalCode::ConfigRefused => match refusal.config.as_ref().and_then(|c| c.key).and_then(|key| label(key, w)) {
                Some(label) => return fill(&w.not_accepted, "setting", label),
                None => &w.settings_broken,
            },
            RefusalCode::ConfigNotWritten => &w.not_saved,
            RefusalCode::StateUnusable => &w.data_folder,
            RefusalCode::MakemkvKeyMalformed => &w.key_malformed,
            RefusalCode::MakemkvKeyNotTaken => &w.key_not_taken,
            RefusalCode::MakemkvKeyConfigured => &w.key_elsewhere,
            RefusalCode::NotEnrolled => &w.not_connected,
            RefusalCode::Stopping => &w.no_worker,
            RefusalCode::ProtocolUnsupported => &w.incompatible,
            RefusalCode::UnknownRequest
            | RefusalCode::Malformed
            | RefusalCode::FrameTooLarge
            | RefusalCode::HelloFirst
            | RefusalCode::NoConfigFile
            | RefusalCode::Unknown => &w.failed,
        };
        text.clone()
    }
}

/// What the window calls a setting; `None` for one it does not show.
fn label(key: ConfigKey, w: &Words) -> Option<&str> {
    match key {
        ConfigKey::Name => Some(&w.name),
        ConfigKey::Scratch | ConfigKey::ScratchPath => Some(&w.scratch),
        ConfigKey::ScratchFloorGib => Some(&w.floor),
        ConfigKey::HardwareOnly => Some(&w.hardware_only),
        ConfigKey::Optical | ConfigKey::OpticalEnabled => Some(&w.optical),
        ConfigKey::OpticalDrives => Some(&w.drives),
        ConfigKey::OpticalMakemkv | ConfigKey::OpticalUseMakemkv => Some(&w.makemkv),
        ConfigKey::OpticalMakemkvRegistered => Some(&w.registered),
        ConfigKey::Version
        | ConfigKey::State
        | ConfigKey::ScratchLabel
        | ConfigKey::CacheMib
        | ConfigKey::Ffmpeg
        | ConfigKey::Nice
        | ConfigKey::LogLevel
        | ConfigKey::LogFile
        | ConfigKey::OpticalKeyFiles
        | ConfigKey::Unknown => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::words::Locale;
    use scryer_transcode_link::control::{CoreFacts, DriveFacts, OpticalFacts};
    use scryer_transcode_link::version::{ProtocolRange, Semver};

    pub(crate) fn worker(state: WorkerState) -> WorkerStatus {
        WorkerStatus {
            state,
            jobs: 0,
            paused: false,
            draining: false,
            connected: false,
            worker_version: Semver::parse("1.2.3").unwrap(),
            link: ProtocolRange::OURS,
            core: None,
            link_error: None,
            exit_code: None,
            problems: vec![],
            optical: None,
            optical_on: false,
            ffmpeg: None,
            makemkv_key: None,
            detected: None,
        }
    }

    #[test]
    fn each_state_of_the_worker_is_one_of_the_app() {
        let at = |state| Status::of(&worker(state));
        assert_eq!(at(WorkerState::Ready), Status::Ready);
        assert_eq!(at(WorkerState::NotEnrolled), Status::NotConnected);
        assert_eq!(at(WorkerState::Unknown), Status::Unknown);
        let mut w = worker(WorkerState::Connecting);
        w.core = Some(CoreFacts { address: "scryer.example:1".into(), link: None });
        w.link_error = Some(LinkCause::Known(ErrorKind::Timeout));
        let words = Locale::En.words().unwrap();
        let said = Status::of(&w).said(&words);
        assert!(said.text.contains("scryer.example:1"));
        assert_eq!(said.detail, Some(words.unreachable.clone()));
        assert_eq!(said.tone, Tone::Trouble);
    }

    #[test]
    fn only_a_certificate_that_is_not_trusted_can_be_passed_over() {
        let words = Locale::En.words().unwrap();
        for state in [WorkerState::Connecting, WorkerState::Paused] {
            let mut w = worker(state);
            assert!(!Status::of(&w).untrusted());
            w.link_error = Some(LinkCause::Known(ErrorKind::Tls));
            assert!(!Status::of(&w).untrusted());
            w.link_error = Some(LinkCause::Known(ErrorKind::TlsCertificate));
            assert!(Status::of(&w).untrusted());
            assert_eq!(Status::of(&w).said(&words).detail, Some(words.untrusted.clone()));
        }
        let failed = |kind| Failure::Refused(Box::new(Refusal { link: Some(LinkCause::Known(kind)), ..RefusalCode::EnrolmentFailed.into() }));
        assert!(failed(ErrorKind::TlsCertificate).untrusted() && !failed(ErrorKind::Tls).untrusted());
        assert_eq!(failed(ErrorKind::TlsCertificate).said(&words), words.untrusted);
    }

    #[test]
    fn a_paused_worker_still_says_scryer_is_not_reached() {
        let words = Locale::En.words().unwrap();
        let mut w = worker(WorkerState::Paused);
        w.link_error = Some(LinkCause::Known(ErrorKind::Io));
        assert_eq!(Status::of(&w).said(&words).detail, Some(words.unreachable.clone()));
        w.connected = true;
        assert_eq!(Status::of(&w).said(&words).detail, None);
    }

    #[test]
    fn what_needs_a_person_is_named() {
        let mut w = worker(WorkerState::NeedsAttention);
        assert_eq!(Status::of(&w), Status::Attention(Attention::Unsaid));
        w.optical = Some(OpticalFacts { drives: vec![DriveFacts { id: "d".into(), state: DriveState::Faulted, formats: vec![] }], makemkv: None });
        assert_eq!(Status::of(&w), Status::Attention(Attention::Drive));
        let denied = DriveFacts { id: "e".into(), state: DriveState::PermissionDenied, formats: vec![] };
        w.optical.as_mut().unwrap().drives.push(denied);
        assert_eq!(Status::of(&w), Status::Attention(Attention::DriveDenied));
        let words = Locale::En.words().unwrap();
        assert_eq!(Status::of(&w).said(&words).detail.as_deref(), Some(drive_denied(&words)));
        assert!(drive_denied_on(true, &words).contains("System Settings"));
        assert!(!drive_denied_on(false, &words).contains("System Settings"));
        w.problems = vec![ProblemCode::Paused, ProblemCode::FfmpegMissing];
        assert_eq!(Status::of(&w), Status::Attention(Attention::Problem(ProblemCode::FfmpegMissing)));
    }

    #[test]
    fn a_worker_is_started_again_only_where_that_can_help() {
        for code in [None, Some(0), Some(1), Some(101), Some(-1)] {
            assert_eq!(Follow::after(code), Follow::Again, "{code:?}");
        }
        assert_eq!(Follow::after(Some(5)), Follow::AgainInUse);
        for reason in [
            ExitReason::Usage,
            ExitReason::StateUnusable,
            ExitReason::ScratchUnusable,
            ExitReason::NotEnrolled,
            ExitReason::Refused,
            ExitReason::CoreNotTrusted,
        ] {
            assert_eq!(Follow::after(Some(reason.code().into())), Follow::Hold(Ending::Reason(reason)));
        }
    }

    #[test]
    fn every_refusal_and_link_error_has_words() {
        let words = Locale::En.words().unwrap();
        for code in RefusalCode::ALL {
            assert!(!Failure::Refused(Box::new((*code).into())).said(&words).contains("{{"), "{code:?}");
        }
        for kind in ErrorKind::ALL {
            assert!(!link(LinkCause::Known(*kind), &words).contains("{{"), "{kind:?}");
        }
    }
}
