//! The worker's settings. Every bound and interval the worker runs by is
//! here, with its default; nothing is read from test-only environment
//! variables.

use crate::worker::makemkv_key::KeyPlace;
use std::path::PathBuf;
use std::time::Duration;

use scryer_transcode_link::checkin::FfmpegSource;
use scryer_transcode_link::enrol::{CoreAddress, CoreCertificate};
use scryer_transcode_link::log::{BATCH_DELAY, Level};
use scryer_transcode_link::version::Distribution;

use crate::cache::CACHE_UNITS;

/// Default bound on a pass's field samples ([`Timeouts::field_scan`]):
/// at most `MAX_SPANS + 1` reads of `SPAN_FRAMES` (300) frames each after a
/// seek. Thirteen reads of 300 SD or 1080i MPEG-2 or H.264 frames decode
/// in seconds on any worker that can encode them; five minutes leaves a
/// slow worker reading over the link more than ten times that.
pub const FIELD_SCAN_BOUND: Duration = Duration::from_secs(300);

/// Default bound on the read of every frame's time of a soft telecine whose
/// pass asks for film's rate ([`Timeouts::film_times`]): a software decode
/// of the whole source and nothing else. Two hours of DVD film decode in a
/// minute or two; an hour leaves a slow worker reading over the link far
/// more than that.
pub const FILM_TIMES_BOUND: Duration = Duration::from_secs(3600);

/// Default bound on a menu text pass ([`Timeouts::menu_text`]): at most
/// `MAX_MENU_PICTURES` (512) small pictures, about 20 ms each on a desktop
/// core.
pub const MENU_TEXT_BOUND: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
pub struct Timeouts {
    /// TCP connect to the core.
    pub connect: Duration,
    /// The whole handshake.
    pub handshake: Duration,
    /// An h2 ping goes out this often, and the link is dropped when its
    /// answer takes longer than `ping_timeout`.
    pub ping_every: Duration,
    pub ping_timeout: Duration,
    /// A pass with no source read, output or log line for this long is
    /// stopped.
    pub pass_stall: Duration,
    /// How long a stopped ffmpeg has to end. One that does not ends its
    /// pass `PASS_STOP_TIMED_OUT`, and its resource remains busy until it
    /// has ended.
    pub stop_wait: Duration,
    /// How long the worker waits for its passes to end when it stops.
    pub stopping: Duration,
    /// How long a starting worker waits for the first look at its drives
    /// before it dials. macOS holds that look until the person answers
    /// whether the app may read discs.
    pub first_look: Duration,
    /// All of one pass's field samples together
    /// (`scryer_transcode_command::field_scan`). A scan that has not
    /// finished by then ends its pass `PASS_FIELD_SCAN_TIMED_OUT`: a source
    /// too slow to sample is a fault, not evidence of a class.
    pub field_scan: Duration,
    /// The read of every frame's time that follows a scan which found a
    /// soft telecine, for a pass that asks for film's rate. One that has
    /// not finished by then leaves the source's own times and says so in
    /// the report; the pass runs.
    pub film_times: Duration,
    /// A menu text pass's one read of its pictures. One that has not
    /// finished by then ends `PASS_MENU_TEXT_TIMED_OUT`.
    pub menu_text: Duration,
    /// Any single wait of the source cache for data from the core.
    pub data_wait: Duration,
    /// One request to the core that carries no source or output data.
    pub request: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(15),
            handshake: Duration::from_secs(30),
            ping_every: Duration::from_secs(10),
            ping_timeout: Duration::from_secs(20),
            pass_stall: Duration::from_secs(120),
            stop_wait: scryer_transcode_run::supervise::STOP_WAIT,
            stopping: scryer_transcode_link::exit::STOP_BOUND,
            first_look: Duration::from_secs(10),
            field_scan: FIELD_SCAN_BOUND,
            film_times: FILM_TIMES_BOUND,
            menu_text: MENU_TEXT_BOUND,
            data_wait: Duration::from_secs(120),
            request: Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Intervals {
    /// A heartbeat: status only, no disk write.
    pub heartbeat: Duration,
    /// The scratch write test and hardware probes run at start, then this
    /// often (and on `Push::Recheck`), only while the encoder is free.
    pub recheck: Duration,
    /// How long log records gather before a batch goes up.
    pub log_batch: Duration,
    /// Redial backoff: doubles from `backoff_min` to `backoff_max`.
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// Redial after the core refused this worker's protocol version (a
    /// signed refusal that does not stop the worker): slow, since only an
    /// upgrade of one side changes the answer.
    pub refused_retry: Duration,
    /// With disc reading on, the drive inventory is looked at this often,
    /// besides the backend's own change events. A look reads drive status
    /// only: it does not spin a disc or write anything.
    pub drive_poll: Duration,
    /// The least time between two status events on the control channel;
    /// changes in between are told together.
    pub control_status: Duration,
}

impl Default for Intervals {
    fn default() -> Self {
        Self {
            heartbeat: Duration::from_secs(15),
            recheck: Duration::from_secs(6 * 3600),
            log_batch: BATCH_DELAY,
            backoff_min: Duration::from_millis(200),
            backoff_max: Duration::from_secs(30),
            refused_retry: Duration::from_secs(15 * 60),
            drive_poll: Duration::from_secs(3),
            control_status: Duration::from_millis(250),
        }
    }
}

/// The synthetic drive's readers, for tests that configure them.
#[cfg(any(test, feature = "optical-fake"))]
pub use scryer_transcode_optical::java_files::JavaFiles;
/// A synthetic disc with a menu, for tests that read one.
#[cfg(any(test, feature = "optical-fake"))]
pub use scryer_transcode_optical::menu_fixture;
/// The reader of chosen titles, run against a stand-in, for tests that
/// configure it.
#[cfg(any(test, feature = "optical-fake"))]
pub use scryer_transcode_optical::reader::dvdcss::GaveWay;
#[cfg(any(test, feature = "optical-fake"))]
pub use scryer_transcode_optical::reader::makemkv::{KeyHome, MakeMkv};
#[cfg(any(test, feature = "optical-fake"))]
pub use scryer_transcode_optical::{FakeDisc, FakeFaults, FakeGate, FakeMenuClips, FakeRanges, FakeReader};

/// Whether the worker reads discs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DiscReading {
    /// Switched on: also with no drive, which may be attached later.
    On,
    #[default]
    Off,
    /// Nobody chose: on when a drive is attached as the worker starts.
    WhereADriveIs,
}

impl DiscReading {
    /// `chosen` as the flags and the file give it.
    pub fn of(chosen: Option<bool>) -> Self {
        match chosen {
            Some(true) => Self::On,
            Some(false) => Self::Off,
            None => Self::WhereADriveIs,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct OpticalConfig {
    /// `--optical`, `--no-optical`, or neither. While discs are not read
    /// nothing else here has any effect.
    pub reading: DiscReading,
    /// `--optical-drive`: only these drives; empty means every one found.
    pub drives: Vec<PathBuf>,
    /// `--keydb`, repeatable: the worker's own FreeMKV key files, asked
    /// before any Scryer hands it, and both before the key file a release
    /// ships beside the worker. None is needed for disc reading to be on.
    /// Their paths come from here only, never from a job or a search of the
    /// system.
    pub keydb: Vec<PathBuf>,
    /// `--makemkv`: the MakeMKV executable. Without it the worker looks
    /// for makemkvcon on `PATH` and in MakeMKV's install folder
    /// ([`crate::discover::makemkv`]).
    pub makemkv: Option<PathBuf>,
    /// `--no-makemkv`: MakeMKV is not used, whatever registration or key
    /// there is, and the check-in names no such reader.
    pub no_makemkv: bool,
    /// `--makemkv-registered`: the operator states a MakeMKV registration is
    /// present, where the worker cannot find that out (macOS). On Linux and
    /// Windows it does, and this has no effect.
    pub makemkv_registered: bool,
    /// `SCRYER_TRANSCODE_MAKEMKV_KEY` or `--makemkv-key-file`: the
    /// operator's MakeMKV registration key, checked. Wins over a key Scryer
    /// hands, and on Linux over the registration in MakeMKV's own settings;
    /// on Windows it replaces no registration the operator made.
    /// Its `Debug` shows no key.
    pub makemkv_key: Option<scryer_transcode_link::keys::MakeMkvKey>,
    /// `--optical-keep-menu`: a development aid, off without it. The files
    /// fetched for each disc's menu are also copied into a new folder of this
    /// one, `menu-1` and on, to draw the menu again without the disc. Nothing
    /// there is changed or removed, and nothing else reads it.
    pub keep_menu: Option<PathBuf>,
    #[cfg(any(test, feature = "optical-fake"))]
    pub fake: Option<PathBuf>,
    /// The fake readers of the synthetic drive, in place of its default
    /// one. Test controls, never link arguments.
    #[cfg(any(test, feature = "optical-fake"))]
    pub fake_readers: Option<Vec<FakeReader>>,
    /// Where a read of the synthetic drive's own navigation blocks, as on a
    /// device that does not answer. Test controls, never link arguments.
    #[cfg(any(test, feature = "optical-fake"))]
    pub fake_gate: Option<FakeGate>,
    /// The synthetic drive's reader of chosen titles: a MakeMKV adapter
    /// whose executable is a stand-in. Test controls, never link arguments.
    #[cfg(any(test, feature = "optical-fake"))]
    pub fake_title_reader: Option<scryer_transcode_optical::reader::makemkv::MakeMkv>,
    /// What fetches the synthetic drive's menu clips; without it the worker
    /// says it cannot. Test controls, never link arguments.
    #[cfg(any(test, feature = "optical-fake"))]
    pub fake_menu_clips: Option<FakeMenuClips>,
    /// Test control: whether MakeMKV takes a key from a settings file here,
    /// in place of the platform's answer ([`OpticalConfig::makemkv_takes_key`]).
    #[cfg(test)]
    pub makemkv_takes_key_here: Option<bool>,
    /// Test control: a stand-in for the Windows registry.
    #[cfg(test)]
    pub(crate) makemkv_registry_here: Option<std::sync::Arc<dyn crate::worker::makemkv_key::KeyStore>>,
}

impl OpticalConfig {
    /// Whether the worker can give MakeMKV a key on this platform: Linux
    /// and Windows. Where MakeMKV keeps it on macOS is not known.
    pub fn makemkv_takes_key(&self) -> bool {
        match self.makemkv_key_place() {
            KeyPlace::Home | KeyPlace::Registry(_) => true,
            KeyPlace::Nowhere => false,
        }
    }

    /// Where the worker puts the key MakeMKV takes.
    pub(crate) fn makemkv_key_place(&self) -> KeyPlace {
        #[cfg(test)]
        if let Some(store) = &self.makemkv_registry_here {
            return KeyPlace::Registry(store.clone());
        }
        #[cfg(test)]
        if let Some(here) = self.makemkv_takes_key_here {
            return if here { KeyPlace::Home } else { KeyPlace::Nowhere };
        }
        // A test's synthetic drive never reaches the account's registry.
        #[cfg(all(windows, any(test, feature = "optical-fake")))]
        if self.fake.is_some() {
            return KeyPlace::Nowhere;
        }
        #[cfg(windows)]
        let place = KeyPlace::Registry(std::sync::Arc::new(crate::worker::makemkv_key::AccountRegistry));
        #[cfg(target_os = "linux")]
        let place = KeyPlace::Home;
        #[cfg(not(any(windows, target_os = "linux")))]
        let place = KeyPlace::Nowhere;
        place
    }
}

/// `--control-stdio`: the worker is run by a program on its own machine
/// that speaks to it ([`scryer_transcode_link::control`]).
#[derive(Debug, Clone, Default)]
pub struct ControlConfig {
    /// `--config`: the file the program may read and replace.
    pub config_file: Option<PathBuf>,
    /// The settings given as flags, which win over the file.
    pub flags: crate::config_file::Settings,
}

#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub optical: OpticalConfig,
    /// The worker name the operator set. Without one the worker sends no
    /// name (never the host name).
    pub name: Option<String>,
    /// Private folder for the worker key and the pinned core key.
    pub state: PathBuf,
    /// Private folder for runs, spill and probes. One worker process holds
    /// it at a time.
    pub scratch: PathBuf,
    /// A label the operator gave the scratch, shown instead of its path.
    pub scratch_label: Option<String>,
    /// Below this much free scratch space the worker takes no job.
    pub scratch_floor_bytes: u64,
    pub ffmpeg: PathBuf,
    pub ffmpeg_source: FfmpegSource,
    pub distribution: Distribution,
    /// Set by the all-in-one image's entry point.
    pub launcher_image: bool,
    /// The core address; when unset, the one saved at enrolment.
    pub core: Option<CoreAddress>,
    /// [`CoreCertificate::Any`] is saved for the core the worker is enrolled
    /// with or enrols with now, and holds until the next enrolment; the
    /// other leaves what is saved.
    pub core_certificate: CoreCertificate,
    /// The enrolment string, taken once.
    pub enrol: Option<String>,
    /// RAM for one job's source cache, in 64 KiB units beyond the pinned
    /// pre-fetch.
    pub cache_units: usize,
    /// Refuse passes that use a software video encoder.
    pub hardware_only: bool,
    /// Run ffmpeg at a lower scheduling priority.
    pub nice: bool,
    /// Level of the worker's own local log.
    pub local_log_level: Level,
    /// `--log-file`: the local log goes to a file of this name in the state
    /// folder ([`crate::log_file`]) instead of to standard error.
    pub log_file: Option<String>,
    /// The control channel; without it the worker takes no word from its
    /// own machine and a pause told over it earlier has no effect.
    pub control: Option<ControlConfig>,
    pub timeouts: Timeouts,
    pub intervals: Intervals,
}

/// Default floor: 10 GiB.
pub const DEFAULT_SCRATCH_FLOOR: u64 = 10 << 30;

impl WorkerConfig {
    pub fn new(state: PathBuf, scratch: PathBuf, ffmpeg: PathBuf) -> Self {
        Self {
            optical: OpticalConfig::default(),
            name: None,
            state,
            scratch,
            scratch_label: None,
            scratch_floor_bytes: DEFAULT_SCRATCH_FLOOR,
            ffmpeg,
            ffmpeg_source: FfmpegSource::Operator,
            distribution: Distribution::Standalone,
            launcher_image: false,
            core: None,
            core_certificate: CoreCertificate::Trusted,
            enrol: None,
            cache_units: CACHE_UNITS,
            hardware_only: false,
            nice: true,
            local_log_level: Level::Info,
            log_file: None,
            control: None,
            timeouts: Timeouts::default(),
            intervals: Intervals::default(),
        }
    }

    /// The all-in-one image: its entry point passes `--image`.
    pub fn image(mut self) -> Self {
        self.launcher_image = true;
        self.distribution = Distribution::Container;
        self.ffmpeg_source = FfmpegSource::Bundled;
        self
    }
}
