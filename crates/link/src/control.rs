//! The worker's control channel: what a program on the worker's own machine,
//! such as a tray app that started it, says to it and hears from it. It is
//! not part of the link to the core, and a core never speaks it.
//!
//! Both ways carry frames: a length (`u32`, big-endian) and that many bytes
//! of JSON, at most [`MAX_FRAME`]. The program sends [`Request`]s, each with
//! an id of its choosing; the worker answers each with one [`Reply`] of the
//! same id, not always in the order asked, and sends events (a reply with no
//! id) when its status changes. What a side does not know is told as
//! unknown and never ends the channel: a request is refused
//! ([`RefusalCode::UnknownRequest`]), a message, state or code read by an
//! older program is its type's `Unknown`.
//!
//! The first request is [`Request::Hello`], with the control protocols the
//! program speaks. Anything else before it is refused.
//!
//! Two secrets travel here: the enrolment string, in [`Request::Enrol`], and
//! the operator's MakeMKV registration key, in [`Request::MakemkvKey`]. The
//! buffers of this module that hold them are zeroed when dropped, and no
//! error carries what was read.

use std::fmt;

use serde::de::{self, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::Zeroizing;

use scryer_transcode_command::MENU_TEXT_FILTERS;
use scryer_transcode_command::menu_frames::MENU_FRAME_TONEMAP_FILTERS;

use crate::capabilities::Listing;
use crate::checkin::{
    DiscFormat, DriveState, Ffmpeg, FfmpegRelease, FfmpegSource, ForkLevel, GpuVendor, Hardware, HwProbe, IoKind, MAX_ENCODERS, MAX_PROBES, ProbeFailure,
    ProbeKind, ProblemCode, ReaderMissing, Registration,
};
use crate::enrol::CoreCertificate;
use crate::error::ErrorKind;
use crate::exit::ExitReason;
use crate::log::Level;
use crate::messages::HwFamily;
use crate::version::{ProtocolRange, Semver};

/// The control protocols this build speaks.
pub const CONTROL_PROTOCOL: ProtocolRange = ProtocolRange { current: 1, min: 1 };
/// Largest frame either way. The largest message holds the worker's
/// configuration, whose file is at most 64 KiB; JSON may spell one byte of
/// it in two.
pub const MAX_FRAME: usize = 256 << 10;

/// One thing read from the other side.
#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    /// A whole frame's JSON.
    Body(Zeroizing<Vec<u8>>),
    /// A frame longer than [`MAX_FRAME`], with the length it states. Its
    /// bytes are passed over unread and the frame after it is read.
    TooLarge(u32),
}

/// Splits what arrives into frames, whatever the chunks. It holds one frame
/// at most, in a buffer made once its length is known and never grown, so
/// no copy of a secret is left behind.
#[derive(Default)]
pub struct FrameReader {
    head: Vec<u8>,
    body: Option<(Zeroizing<Vec<u8>>, usize)>,
    skip: u32,
}

/// Bytes of a frame's length.
const HEAD: usize = 4;

/// Take up to `most` bytes off the front of `input`.
fn take<'a>(input: &mut &'a [u8], most: usize) -> &'a [u8] {
    let (front, rest) = input.split_at(most.min(input.len()));
    *input = rest;
    front
}

impl FrameReader {
    /// The next frame, taking the bytes read off `input`. `None` once
    /// `input` is empty and more is needed.
    pub fn next(&mut self, input: &mut &[u8]) -> Option<Frame> {
        loop {
            if self.skip > 0 {
                let passed = take(input, usize::try_from(self.skip).unwrap_or(usize::MAX)).len();
                // Never more than `skip`, so it fits.
                self.skip = self.skip.saturating_sub(u32::try_from(passed).unwrap_or(u32::MAX));
                if self.skip > 0 {
                    return None;
                }
            }
            if let Some((mut body, len)) = self.body.take() {
                let missing = len.saturating_sub(body.len());
                body.extend_from_slice(take(input, missing));
                if body.len() == len {
                    return Some(Frame::Body(body));
                }
                self.body = Some((body, len));
                return None;
            }
            self.head.extend_from_slice(take(input, HEAD.saturating_sub(self.head.len())));
            let Ok(head) = <[u8; HEAD]>::try_from(self.head.as_slice()) else { return None };
            self.head.clear();
            let stated = u32::from_be_bytes(head);
            match usize::try_from(stated).ok().filter(|len| *len <= MAX_FRAME) {
                Some(len) => self.body = Some((Zeroizing::new(Vec::with_capacity(len)), len)),
                None => {
                    self.skip = stated;
                    return Some(Frame::TooLarge(stated));
                }
            }
        }
    }

    /// Bytes held of a frame that is not whole yet.
    pub fn buffered(&self) -> usize {
        self.head.len() + self.body.as_ref().map_or(0, |(b, _)| b.len())
    }
}

/// Why a message was not made into a frame or read from one. It never holds
/// what was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlError {
    /// Not JSON, or JSON that is no message of this channel.
    Malformed,
    /// Longer than [`MAX_FRAME`].
    TooLarge,
}

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Malformed => "not a control message",
            Self::TooLarge => "a control message past its limit",
        })
    }
}

impl std::error::Error for ControlError {}

/// `message` as a frame, zeroed when dropped.
fn frame(message: &impl Serialize, room: usize) -> Result<Zeroizing<Vec<u8>>, ControlError> {
    let mut out = Zeroizing::new(Vec::with_capacity(room + HEAD));
    out.extend_from_slice(&[0; HEAD]);
    serde_json::to_writer(&mut *out, message).map_err(|_| ControlError::Malformed)?;
    let len = out.len().saturating_sub(HEAD);
    let stated = u32::try_from(len).ok().filter(|_| len <= MAX_FRAME).ok_or(ControlError::TooLarge)?;
    for (at, byte) in out.iter_mut().zip(stated.to_be_bytes()) {
        *at = byte;
    }
    Ok(out)
}

/// Text that is a secret: zeroed when dropped, and never shown.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretText(Zeroizing<String>);

impl SecretText {
    pub fn new(text: String) -> Self {
        Self(Zeroizing::new(text))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretText(..)")
    }
}

impl Serialize for SecretText {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for SecretText {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Text;
        impl Visitor<'_> for Text {
            type Value = SecretText;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("text")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<SecretText, E> {
                Ok(SecretText::new(v.to_string()))
            }
        }
        // A type mismatch would quote the value: the cause is dropped with
        // it where a frame is read ([`decode_request`]).
        d.deserialize_str(Text)
    }
}

/// What the program asks of the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Always first. Answered with [`Message::Hello`]; the first status
    /// event follows.
    Hello { protocol: ProtocolRange },
    /// Answered with [`Message::Status`].
    Status,
    /// Take no new job or trial until [`Request::Resume`]; the jobs held go
    /// on. It outlives a restart of the worker. Answered with
    /// [`Message::Done`].
    Pause,
    /// End a pause and a drain, both. Answered with [`Message::Done`].
    Resume,
    /// As a pause, for this process only: once no job is left the status is
    /// [`WorkerState::Drained`] and the worker may be stopped for an update.
    /// Answered with [`Message::Done`] at once.
    Drain,
    /// Enrol with this enrolment string. Answered once the core welcomed the
    /// worker ([`Message::Done`]) or the attempt failed; other requests are
    /// answered meanwhile. The string is used for one attempt and not kept.
    /// `certificate` is saved with the enrolment, in place of what was saved
    /// before; a worker before it passes over it and takes only a trusted
    /// certificate.
    Enrol { enrolment: SecretText, certificate: CoreCertificate },
    /// Take any certificate from the core the worker is enrolled with
    /// ([`CoreCertificate::Any`]), from now on and until it enrols again, and
    /// dial at once if it waits to. Answered with [`Message::Done`] once
    /// saved. A worker before it refuses it with
    /// [`RefusalCode::UnknownRequest`].
    AnyCertificate,
    /// Answered with [`Message::Config`].
    ReadConfig,
    /// Replace the settings in the worker's configuration file with these,
    /// all of them: one left out goes back to its default. Answered with
    /// [`Message::ConfigWritten`].
    WriteConfig { settings: Box<ConfigSettings> },
    /// The MakeMKV registration key the worker holds as its own from now on
    /// and over a restart, kept in its state folder; `None` lets it go. It
    /// is given to MakeMKV where the worker can, never over a registration
    /// the operator made ([`MakeMkvFacts::key_unused`]). Answered with
    /// [`Message::Done`]. A worker before it refuses it with
    /// [`RefusalCode::UnknownRequest`].
    MakemkvKey { key: Option<SecretText> },
    /// Which key the worker shows to a core, made now if it has none yet.
    /// Answered with [`Message::Identity`]. A worker before it refuses it
    /// with [`RefusalCode::UnknownRequest`].
    Identity,
    /// Stop as on a signal: passes are stopped and reported, within
    /// [`crate::exit::STOP_BOUND`]. Answered with [`Message::Done`]; the
    /// channel closes when the worker has ended.
    Stop,
    /// A request this build does not know.
    Unknown,
}

/// A request's name on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    Hello,
    Status,
    Pause,
    Resume,
    Drain,
    Enrol,
    AnyCertificate,
    ReadConfig,
    WriteConfig,
    MakemkvKey,
    Identity,
    Stop,
    #[serde(other)]
    Unknown,
}

impl Request {
    pub fn kind(&self) -> RequestKind {
        match self {
            Self::Hello { .. } => RequestKind::Hello,
            Self::Status => RequestKind::Status,
            Self::Pause => RequestKind::Pause,
            Self::Resume => RequestKind::Resume,
            Self::Drain => RequestKind::Drain,
            Self::Enrol { .. } => RequestKind::Enrol,
            Self::AnyCertificate => RequestKind::AnyCertificate,
            Self::ReadConfig => RequestKind::ReadConfig,
            Self::WriteConfig { .. } => RequestKind::WriteConfig,
            Self::MakemkvKey { .. } => RequestKind::MakemkvKey,
            Self::Identity => RequestKind::Identity,
            Self::Stop => RequestKind::Stop,
            Self::Unknown => RequestKind::Unknown,
        }
    }
}

/// A request as it is written: one flat object. A tagged enum would have
/// serde copy every value on its way in, the secret one too.
#[derive(Serialize)]
struct RequestOut<'a> {
    id: u64,
    request: RequestKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    protocol: Option<ProtocolRange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enrolment: Option<&'a SecretText>,
    #[serde(skip_serializing_if = "CoreCertificate::is_trusted")]
    any_certificate: CoreCertificate,
    #[serde(skip_serializing_if = "Option::is_none")]
    settings: Option<&'a ConfigSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<&'a SecretText>,
}

#[derive(Deserialize)]
struct RequestIn {
    id: u64,
    request: RequestKind,
    #[serde(default)]
    protocol: Option<ProtocolRange>,
    #[serde(default)]
    enrolment: Option<SecretText>,
    #[serde(default)]
    any_certificate: CoreCertificate,
    #[serde(default)]
    settings: Option<Box<ConfigSettings>>,
    #[serde(default)]
    key: Option<SecretText>,
}

/// Room for a request's own words, beside the secret it carries.
const REQUEST_ROOM: usize = 256;

/// `request` as a frame.
pub fn encode_request(id: u64, request: &Request) -> Result<Zeroizing<Vec<u8>>, ControlError> {
    let mut out =
        RequestOut { id, request: request.kind(), protocol: None, enrolment: None, any_certificate: CoreCertificate::Trusted, settings: None, key: None };
    match request {
        Request::Hello { protocol } => out.protocol = Some(*protocol),
        Request::Enrol { enrolment, certificate } => (out.enrolment, out.any_certificate) = (Some(enrolment), *certificate),
        Request::WriteConfig { settings } => out.settings = Some(settings),
        Request::MakemkvKey { key } => out.key = key.as_ref(),
        Request::Status
        | Request::Pause
        | Request::Resume
        | Request::Drain
        | Request::AnyCertificate
        | Request::ReadConfig
        | Request::Identity
        | Request::Stop
        | Request::Unknown => {}
    }
    // Room for the secret at its longest in JSON, so the buffer holding it
    // never moves.
    let room = REQUEST_ROOM + out.enrolment.or(out.key).map_or(0, |s| s.expose().len().saturating_mul(6));
    frame(&out, room)
}

/// The request in a frame's JSON, with its id.
pub fn decode_request(body: &[u8]) -> Result<(u64, Request), ControlError> {
    let r: RequestIn = serde_json::from_slice(body).map_err(|_| ControlError::Malformed)?;
    let request = match r.request {
        RequestKind::Hello => Request::Hello { protocol: r.protocol.filter(|p| p.is_valid()).ok_or(ControlError::Malformed)? },
        RequestKind::Status => Request::Status,
        RequestKind::Pause => Request::Pause,
        RequestKind::Resume => Request::Resume,
        RequestKind::Drain => Request::Drain,
        RequestKind::Enrol => Request::Enrol { enrolment: r.enrolment.ok_or(ControlError::Malformed)?, certificate: r.any_certificate },
        RequestKind::AnyCertificate => Request::AnyCertificate,
        RequestKind::ReadConfig => Request::ReadConfig,
        RequestKind::WriteConfig => Request::WriteConfig { settings: r.settings.ok_or(ControlError::Malformed)? },
        RequestKind::MakemkvKey => Request::MakemkvKey { key: r.key },
        RequestKind::Identity => Request::Identity,
        RequestKind::Stop => Request::Stop,
        RequestKind::Unknown => Request::Unknown,
    };
    Ok((r.id, request))
}

/// The id in a frame that is no request, so its refusal can name it.
pub fn request_id(body: &[u8]) -> Option<u64> {
    #[derive(Deserialize)]
    struct Id {
        id: u64,
    }
    serde_json::from_slice::<Id>(body).ok().map(|r| r.id)
}

/// What the worker sends: the answer to the request `id`, or an event when
/// there is none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    /// Absent on an event, and on the refusal of a frame that could not be
    /// read far enough to know its id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    pub message: Message,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    Hello {
        /// The control protocols the worker speaks, and the one spoken now.
        protocol: ProtocolRange,
        speaks: u32,
        worker_version: Semver,
    },
    /// The answer to [`Request::Status`], and the one event there is.
    Status {
        status: Box<WorkerStatus>,
    },
    /// Done; nothing more to say.
    Done,
    Config {
        settings: Box<ConfigSettings>,
    },
    /// The settings that changed, each with when it takes effect. Empty when
    /// the file already held these settings; it is then not written.
    ConfigWritten {
        changed: Vec<ConfigChange>,
    },
    /// The answer to [`Request::Identity`].
    Identity {
        /// The fingerprint of the worker's public key
        /// ([`crate::crypto::worker_id`]): its id at a core.
        key: String,
    },
    Refused {
        refusal: Refusal,
    },
    /// A message a newer worker sends.
    #[serde(other)]
    Unknown,
}

pub fn encode_reply(reply: &Reply) -> Result<Zeroizing<Vec<u8>>, ControlError> {
    frame(reply, 1024)
}

pub fn decode_reply(body: &[u8]) -> Result<Reply, ControlError> {
    serde_json::from_slice(body).map_err(|_| ControlError::Malformed)
}

/// What the worker is doing, in one word. Where several hold, the first of
/// this list is told; the fields beside it say the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState {
    /// Told to stop, or its program is gone: it ends its passes.
    Stopping,
    /// Finishes the jobs it holds and takes none.
    Draining,
    /// Drained: no job is left.
    Drained,
    Starting,
    /// Looks at what its ffmpeg and hardware can encode.
    Probing,
    /// The core made a decision that dialling again does not change
    /// ([`WorkerStatus::link_error`], [`WorkerStatus::exit_code`]). It waits
    /// for a new enrolment string.
    Refused,
    /// No enrolment is saved. It waits for an enrolment string.
    NotEnrolled,
    /// Takes no new job; [`WorkerStatus::jobs`] may still run.
    Paused,
    /// No link to the core; [`WorkerStatus::link_error`] says why the last
    /// attempt failed.
    Connecting,
    /// Linked, with a [`WorkerStatus::problems`] or a drive someone has to
    /// look at.
    NeedsAttention,
    /// Linked, and holds a job or runs a trial.
    Working,
    /// Linked, idle and able to take a job.
    Ready,
    /// A state a newer worker has.
    #[serde(other)]
    Unknown,
}

/// A link error's cause: an [`ErrorKind`] by its code, or one that this
/// build does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkCause {
    Known(ErrorKind),
    Unknown,
}

/// What an unknown cause is written as. No [`ErrorKind`] has it.
const UNKNOWN_CAUSE: &str = "LINK_UNKNOWN";

impl Serialize for LinkCause {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(match self {
            Self::Known(kind) => kind.code(),
            Self::Unknown => UNKNOWN_CAUSE,
        })
    }
}

impl<'de> Deserialize<'de> for LinkCause {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(ErrorKind::from_code(&String::deserialize(d)?).map_or(Self::Unknown, Self::Known))
    }
}

/// The worker, as the person at its machine is shown it. No title, media
/// path or secret is in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerStatus {
    pub state: WorkerState,
    /// Jobs held now.
    pub jobs: u32,
    pub paused: bool,
    pub draining: bool,
    pub connected: bool,
    pub worker_version: Semver,
    /// The link protocols the worker speaks to a core.
    pub link: ProtocolRange,
    /// The core dialled, or being dialled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core: Option<CoreFacts>,
    /// Why the last dial failed, one with a new enrolment string too; absent
    /// once one succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_error: Option<LinkCause>,
    /// While [`WorkerState::Refused`]: the code a worker without this
    /// channel would have ended with ([`Self::exit_reason`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<u8>,
    /// Health problems as the core is told them, without those another field
    /// says ([`ProblemCode::Probing`], [`ProblemCode::Paused`]).
    #[serde(default)]
    pub problems: Vec<ProblemCode>,
    /// Absent when disc reading is off, or its drives were not looked at yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub optical: Option<OpticalFacts>,
    /// Disc reading is on: switched on, or left to the worker
    /// (`optical.enabled` not given) and a drive was there when it started.
    /// Absent when it is not, and from a worker before this field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optical_on: bool,
    /// The ffmpeg in use; absent until it was looked at, and from a worker
    /// before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffmpeg: Option<FfmpegFacts>,
    /// Whether [`Request::MakemkvKey`] is of use here; absent from a worker
    /// before it, which knows no such request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub makemkv_key: Option<MakeMkvKeyFacts>,
    /// What the worker's probes found, as the core is told it at check-in;
    /// absent until they ended, and from a worker before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected: Option<Detected>,
}

impl WorkerStatus {
    pub fn exit_reason(&self) -> Option<ExitReason> {
        self.exit_code.and_then(|c| ExitReason::from_code(c.into()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreFacts {
    /// `host:port`.
    pub address: String,
    /// The link protocols the core speaks, once it said so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<ProtocolRange>,
}

/// The worker's ffmpeg ([`crate::checkin::Ffmpeg`]), without what it lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FfmpegFacts {
    pub found: bool,
    /// Its own version line, for people. Never compared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<FfmpegRelease>,
    /// Scryer's own build, at this fix level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<ForkLevel>,
    pub source: FfmpegSource,
}

/// What this machine can encode and decode with, and what the worker's ffmpeg
/// does beyond that. Built from the check-in's own facts, never from a second
/// probe.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Detected {
    /// Every hardware probe, passed or not; at most [`MAX_PROBES`].
    #[serde(default)]
    pub hardware: Vec<HardwareFacts>,
    /// The software encoders the worker uses, by ffmpeg's names; at most
    /// [`MAX_ENCODERS`].
    #[serde(default)]
    pub software_encoders: Vec<String>,
    /// One entry for each [`Feature`] the worker knows.
    #[serde(default)]
    pub features: Vec<FeatureFacts>,
}

/// One hardware encoder or decoder, tried on one device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareFacts {
    pub kind: ProbeKind,
    pub codec: DetectedCodec,
    /// ffmpeg's name for the encoder, or for the codec decoded.
    pub name: String,
    pub family: HwFamily,
    /// The worker's id of the device (`gpu0`), for families tried on each.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default)]
    pub vendor: GpuVendor,
    /// The depths it encoded; empty for a decoder and for what was refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bit_depths: Vec<u8>,
    /// Why it was refused; absent when it passed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<ProbeFailure>,
    /// Why an encoder that passed was refused at 10 bits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ten_bit_failure: Option<ProbeFailure>,
}

/// The codecs the worker tries hardware with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectedCodec {
    Av1,
    Hevc,
    H264,
    #[serde(other)]
    Unknown,
}

impl DetectedCodec {
    /// Of a probe's name: an encoder's (`hevc_vaapi`) or a codec's (`hevc`).
    fn of(name: &str) -> Self {
        match name.split('_').next() {
            Some("av1") => Self::Av1,
            Some("hevc") => Self::Hevc,
            Some("h264") => Self::H264,
            _ => Self::Unknown,
        }
    }
}

/// What a job may need of ffmpeg beyond an encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Feature {
    /// HDR pictures made SDR.
    ToneMapping,
    /// The words painted into a disc's menus read.
    TextRecognition,
    /// Discs read, and their menus drawn: only Scryer's own ffmpeg does.
    DiscMenus,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeatureState {
    Available,
    Missing,
    /// ffmpeg's listing of it could not be read; also a state a newer worker
    /// knows.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureFacts {
    pub feature: Feature,
    pub state: FeatureState,
}

impl Detected {
    pub fn of(ffmpeg: &Ffmpeg, hardware: &Hardware) -> Self {
        let listed = &ffmpeg.capabilities;
        let filters = |needed: &[&str]| {
            if !ffmpeg.found {
                FeatureState::Missing
            } else if listed.unavailable.contains(&Listing::Filters) {
                FeatureState::Unknown
            } else if needed.iter().all(|f| listed.filters.iter().any(|l| l == f)) {
                FeatureState::Available
            } else {
                FeatureState::Missing
            }
        };
        let disc = if ffmpeg.does_disc_and_menu_work() { FeatureState::Available } else { FeatureState::Missing };
        Self {
            hardware: hardware.probes.iter().take(MAX_PROBES).map(|p| HardwareFacts::of(p, hardware)).collect(),
            software_encoders: ffmpeg.encoders.iter().take(MAX_ENCODERS).cloned().collect(),
            features: vec![
                FeatureFacts { feature: Feature::ToneMapping, state: filters(&MENU_FRAME_TONEMAP_FILTERS) },
                FeatureFacts { feature: Feature::TextRecognition, state: filters(&MENU_TEXT_FILTERS) },
                FeatureFacts { feature: Feature::DiscMenus, state: disc },
            ],
        }
    }
}

impl HardwareFacts {
    fn of(probe: &HwProbe, hardware: &Hardware) -> Self {
        // A family tried with no device is listed on the one it belongs to.
        let on = hardware.devices.iter().find(|d| match &probe.device {
            Some(id) => &d.id == id,
            None => d.families.contains(&probe.family),
        });
        let depths = (probe.kind == ProbeKind::Encode)
            .then(|| hardware.encoder_depths.iter().find(|d| d.encoder == probe.name && d.family == probe.family && d.device == probe.device))
            .flatten();
        Self {
            kind: probe.kind,
            codec: DetectedCodec::of(&probe.name),
            name: probe.name.clone(),
            family: probe.family,
            device: probe.device.clone(),
            vendor: on.map_or(GpuVendor::Unknown, |d| d.vendor),
            bit_depths: depths.map(|d| d.bit_depths.clone()).unwrap_or_default(),
            failure: probe.failure,
            ten_bit_failure: depths.and_then(|d| d.ten_bit_failure),
        }
    }

    pub fn passed(&self) -> bool {
        self.failure.is_none()
    }
}

/// The MakeMKV registration key, without the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MakeMkvKeyFacts {
    /// This platform's worker can give MakeMKV a key.
    pub taken: bool,
    /// The worker holds one of its own.
    pub held: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpticalFacts {
    pub drives: Vec<DriveFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub makemkv: Option<MakeMkvFacts>,
}

/// A drive, without its disc's label, which usually names the film.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveFacts {
    /// The worker's own name for it; never a device path.
    pub id: String,
    pub state: DriveState,
    pub formats: Vec<DiscFormat>,
}

/// MakeMKV as the worker finds it ([`crate::checkin::Reader`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MakeMkvFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub ready: bool,
    pub missing: ReaderMissing,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration: Option<Registration>,
    /// The operator's own registration is in use, and the key the worker
    /// holds was not applied.
    pub key_unused: bool,
}

/// Why a request was refused. A released code is never renamed or reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RefusalCode {
    /// The worker does not know this request.
    #[serde(rename = "CONTROL_UNKNOWN_REQUEST")]
    UnknownRequest,
    /// The frame is not JSON, or lacks what its request needs.
    #[serde(rename = "CONTROL_MALFORMED")]
    Malformed,
    /// The frame is longer than [`Refusal::limit`]; it was passed over.
    #[serde(rename = "CONTROL_FRAME_TOO_LARGE")]
    FrameTooLarge,
    /// A request before [`Request::Hello`].
    #[serde(rename = "CONTROL_HELLO_FIRST")]
    HelloFirst,
    /// The two sides have no control protocol in common;
    /// [`Refusal::protocol`] is the worker's.
    #[serde(rename = "CONTROL_PROTOCOL_UNSUPPORTED")]
    ProtocolUnsupported,
    /// The worker is stopping.
    #[serde(rename = "CONTROL_STOPPING")]
    Stopping,
    /// The worker's state folder could not be written.
    #[serde(rename = "CONTROL_STATE_UNUSABLE")]
    StateUnusable,
    /// The text is no enrolment string.
    #[serde(rename = "CONTROL_ENROLMENT_MALFORMED")]
    EnrolmentMalformed,
    /// The core could not be reached or did not take the worker:
    /// [`Refusal::link`] says why.
    #[serde(rename = "CONTROL_ENROLMENT_FAILED")]
    EnrolmentFailed,
    /// Another enrolment is under way.
    #[serde(rename = "CONTROL_ENROLMENT_UNDER_WAY")]
    EnrolmentUnderWay,
    /// The worker is linked to its core and holds a job of it: drain it
    /// first.
    #[serde(rename = "CONTROL_JOBS_HELD")]
    JobsHeld,
    /// The worker was started without a configuration file.
    #[serde(rename = "CONTROL_NO_CONFIG_FILE")]
    NoConfigFile,
    /// The settings, or the file as it is, are refused: [`Refusal::config`]
    /// says why.
    #[serde(rename = "CONTROL_CONFIG_REFUSED")]
    ConfigRefused,
    /// The configuration file could not be written ([`Refusal::io`]). The
    /// file is as it was.
    #[serde(rename = "CONTROL_CONFIG_NOT_WRITTEN")]
    ConfigNotWritten,
    /// The text is no MakeMKV registration key.
    #[serde(rename = "CONTROL_MAKEMKV_KEY_MALFORMED")]
    MakemkvKeyMalformed,
    /// On this platform the worker cannot give MakeMKV a key
    /// ([`MakeMkvKeyFacts::taken`]).
    #[serde(rename = "CONTROL_MAKEMKV_KEY_NOT_TAKEN")]
    MakemkvKeyNotTaken,
    /// The worker was started with a key, which wins.
    #[serde(rename = "CONTROL_MAKEMKV_KEY_CONFIGURED")]
    MakemkvKeyConfigured,
    /// The worker is enrolled with no core.
    #[serde(rename = "CONTROL_NOT_ENROLLED")]
    NotEnrolled,
    /// A refusal of a newer worker.
    #[serde(other, rename = "CONTROL_UNKNOWN")]
    Unknown,
}

impl RefusalCode {
    /// Every refusal this build makes.
    pub const ALL: &[Self] = &[
        Self::UnknownRequest,
        Self::Malformed,
        Self::FrameTooLarge,
        Self::HelloFirst,
        Self::ProtocolUnsupported,
        Self::Stopping,
        Self::StateUnusable,
        Self::EnrolmentMalformed,
        Self::EnrolmentFailed,
        Self::EnrolmentUnderWay,
        Self::JobsHeld,
        Self::NoConfigFile,
        Self::ConfigRefused,
        Self::ConfigNotWritten,
        Self::MakemkvKeyMalformed,
        Self::MakemkvKeyNotTaken,
        Self::MakemkvKeyConfigured,
        Self::NotEnrolled,
    ];
}

/// A refusal and its facts; each field is of the codes that name it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub code: RefusalCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<LinkCause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<ConfigFault>,
    /// Why the file could not be read or written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io: Option<IoKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<ProtocolRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
}

impl From<RefusalCode> for Refusal {
    fn from(code: RefusalCode) -> Self {
        Self { code, link: None, config: None, io: None, protocol: None, limit: None }
    }
}

/// A key of the worker's configuration file, as the file spells it with its
/// table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConfigKey {
    #[serde(rename = "version")]
    Version,
    #[serde(rename = "name")]
    Name,
    #[serde(rename = "state")]
    State,
    #[serde(rename = "scratch")]
    Scratch,
    #[serde(rename = "scratch.path")]
    ScratchPath,
    #[serde(rename = "scratch.label")]
    ScratchLabel,
    #[serde(rename = "scratch.floor_gib")]
    ScratchFloorGib,
    #[serde(rename = "cache_mib")]
    CacheMib,
    #[serde(rename = "ffmpeg")]
    Ffmpeg,
    #[serde(rename = "hardware_only")]
    HardwareOnly,
    #[serde(rename = "nice")]
    Nice,
    #[serde(rename = "log_level")]
    LogLevel,
    #[serde(rename = "log_file")]
    LogFile,
    #[serde(rename = "optical")]
    Optical,
    #[serde(rename = "optical.enabled")]
    OpticalEnabled,
    #[serde(rename = "optical.drives")]
    OpticalDrives,
    #[serde(rename = "optical.key_files")]
    OpticalKeyFiles,
    #[serde(rename = "optical.makemkv")]
    OpticalMakemkv,
    #[serde(rename = "optical.makemkv_registered")]
    OpticalMakemkvRegistered,
    #[serde(rename = "optical.use_makemkv")]
    OpticalUseMakemkv,
    /// A key a newer worker has.
    #[serde(other, rename = "unknown")]
    Unknown,
}

/// The settings of the worker's configuration file, by the names the file
/// gives them; `None` is a key left out, so its default. Paths are text, as
/// in the file.
///
/// A key that is none of them is not dropped in silence: its name is kept in
/// [`Self::stranger`], never its value, for the worker to refuse.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ConfigSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(rename = "scratch.path", skip_serializing_if = "Option::is_none")]
    pub scratch_path: Option<String>,
    #[serde(rename = "scratch.label", skip_serializing_if = "Option::is_none")]
    pub scratch_label: Option<String>,
    #[serde(rename = "scratch.floor_gib", skip_serializing_if = "Option::is_none")]
    pub scratch_floor_gib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_mib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ffmpeg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nice: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_level: Option<Level>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_file: Option<String>,
    #[serde(rename = "optical.enabled", skip_serializing_if = "Option::is_none")]
    pub optical_enabled: Option<bool>,
    #[serde(rename = "optical.drives", skip_serializing_if = "Option::is_none")]
    pub optical_drives: Option<Vec<String>>,
    #[serde(rename = "optical.key_files", skip_serializing_if = "Option::is_none")]
    pub optical_key_files: Option<Vec<String>>,
    #[serde(rename = "optical.makemkv", skip_serializing_if = "Option::is_none")]
    pub optical_makemkv: Option<String>,
    #[serde(rename = "optical.makemkv_registered", skip_serializing_if = "Option::is_none")]
    pub optical_makemkv_registered: Option<bool>,
    #[serde(rename = "optical.use_makemkv", skip_serializing_if = "Option::is_none")]
    pub optical_use_makemkv: Option<bool>,
    /// The first key read that is no setting, cut to [`MAX_STRANGER`].
    #[serde(skip)]
    pub stranger: Option<String>,
}

/// Most characters kept of a key that is no setting.
pub const MAX_STRANGER: usize = 64;

/// A setting's name as it is read: a [`ConfigKey`], or the cut text of
/// something else.
enum Named {
    Key(ConfigKey),
    Other(String),
}

impl<'de> Deserialize<'de> for Named {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Name;
        impl Visitor<'_> for Name {
            type Value = Named;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a setting's name")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Named, E> {
                let key = ConfigKey::deserialize(de::value::StrDeserializer::<E>::new(v))?;
                Ok(match key {
                    // No setting of its own: the version is the worker's to
                    // write, and a table is written as its keys.
                    ConfigKey::Version | ConfigKey::Scratch | ConfigKey::Optical | ConfigKey::Unknown => Named::Other(v.chars().take(MAX_STRANGER).collect()),
                    key => Named::Key(key),
                })
            }
        }
        d.deserialize_identifier(Name)
    }
}

impl<'de> Deserialize<'de> for ConfigSettings {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Settings;
        impl<'de> Visitor<'de> for Settings {
            type Value = ConfigSettings;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("the worker's settings")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<ConfigSettings, M::Error> {
                let mut s = ConfigSettings::default();
                while let Some(name) = map.next_key::<Named>()? {
                    let key = match name {
                        Named::Key(key) => key,
                        Named::Other(name) => {
                            map.next_value::<IgnoredAny>()?;
                            s.stranger.get_or_insert(name);
                            continue;
                        }
                    };
                    match key {
                        ConfigKey::Name => s.name = map.next_value()?,
                        ConfigKey::State => s.state = map.next_value()?,
                        ConfigKey::ScratchPath => s.scratch_path = map.next_value()?,
                        ConfigKey::ScratchLabel => s.scratch_label = map.next_value()?,
                        ConfigKey::ScratchFloorGib => s.scratch_floor_gib = map.next_value()?,
                        ConfigKey::CacheMib => s.cache_mib = map.next_value()?,
                        ConfigKey::Ffmpeg => s.ffmpeg = map.next_value()?,
                        ConfigKey::HardwareOnly => s.hardware_only = map.next_value()?,
                        ConfigKey::Nice => s.nice = map.next_value()?,
                        ConfigKey::LogLevel => s.log_level = map.next_value()?,
                        ConfigKey::LogFile => s.log_file = map.next_value()?,
                        ConfigKey::OpticalEnabled => s.optical_enabled = map.next_value()?,
                        ConfigKey::OpticalDrives => s.optical_drives = map.next_value()?,
                        ConfigKey::OpticalKeyFiles => s.optical_key_files = map.next_value()?,
                        ConfigKey::OpticalMakemkv => s.optical_makemkv = map.next_value()?,
                        ConfigKey::OpticalMakemkvRegistered => s.optical_makemkv_registered = map.next_value()?,
                        ConfigKey::OpticalUseMakemkv => s.optical_use_makemkv = map.next_value()?,
                        ConfigKey::Version | ConfigKey::Scratch | ConfigKey::Optical | ConfigKey::Unknown => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(s)
            }
        }
        d.deserialize_map(Settings)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigChange {
    pub key: ConfigKey,
    pub takes_effect: TakesEffect,
}

/// When a changed setting takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TakesEffect {
    /// It already has.
    Now,
    /// When the worker is started again: every setting there is now.
    NextStart,
    /// Not while the worker is started with this setting's flag, which wins
    /// over the file.
    FlagWins,
    #[serde(other)]
    Unknown,
}

/// Why settings, or the file holding them, were refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFault {
    pub code: ConfigCause,
    /// The setting, where it is one of the file's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<ConfigKey>,
    /// The name of an unknown key, cleaned and cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stranger: Option<String>,
    /// Where in the file, both counted from 1. Only for the file as it is,
    /// never for settings that were sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<u64>,
}

/// The causes of the worker's configuration errors that settings or their
/// file can have, by the codes the worker's command line shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConfigCause {
    /// Neither the settings nor the command line name both folders.
    #[serde(rename = "WORKER_CONFIG_FOLDER_MISSING")]
    FolderMissing,
    #[serde(rename = "WORKER_CONFIG_OUT_OF_RANGE")]
    OutOfRange,
    #[serde(rename = "WORKER_CONFIG_TOO_MANY")]
    TooMany,
    #[serde(rename = "WORKER_CONFIG_UNREADABLE")]
    Unreadable,
    #[serde(rename = "WORKER_CONFIG_TOO_LARGE")]
    TooLarge,
    #[serde(rename = "WORKER_CONFIG_SYNTAX")]
    Syntax,
    #[serde(rename = "WORKER_CONFIG_UNKNOWN_KEY")]
    UnknownKey,
    #[serde(rename = "WORKER_CONFIG_WRONG_TYPE")]
    WrongType,
    #[serde(rename = "WORKER_CONFIG_SECRET_IN_FILE")]
    SecretInFile,
    #[serde(rename = "WORKER_CONFIG_VERSION")]
    Version,
    /// A cause of a newer worker, or of its command line only.
    #[serde(other, rename = "WORKER_CONFIG_UNKNOWN")]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkin::{EncoderDepths, GpuDevice};

    fn read_all(bytes: &[u8], step: usize) -> Vec<Frame> {
        let (mut reader, mut out) = (FrameReader::default(), Vec::new());
        for mut chunk in bytes.chunks(step) {
            while let Some(f) = reader.next(&mut chunk) {
                out.push(f);
            }
            assert!(chunk.is_empty() && reader.buffered() <= MAX_FRAME + HEAD);
        }
        assert_eq!(reader.buffered(), 0);
        out
    }

    fn body(frame: &[u8]) -> &[u8] {
        &frame[HEAD..]
    }

    fn settings() -> ConfigSettings {
        ConfigSettings {
            name: Some("box-1".into()),
            state: Some(r"C:\worker\state".into()),
            scratch_path: Some("/srv/scr \"a\"".into()),
            scratch_label: Some("fast".into()),
            scratch_floor_gib: Some(7),
            cache_mib: Some(64),
            ffmpeg: Some("/opt/ff/ffmpeg".into()),
            hardware_only: Some(true),
            nice: Some(false),
            log_level: Some(Level::Debug),
            log_file: Some("worker.log".into()),
            optical_enabled: Some(true),
            optical_drives: Some(vec![]),
            optical_key_files: Some(vec!["a.cfg".into(), "b.cfg".into()]),
            optical_makemkv: Some("bin/makemkvcon".into()),
            optical_makemkv_registered: Some(false),
            optical_use_makemkv: Some(false),
            stranger: None,
        }
    }

    #[test]
    fn requests_round_trip_whatever_the_chunks() {
        let requests = [
            Request::Hello { protocol: CONTROL_PROTOCOL },
            Request::Status,
            Request::Pause,
            Request::Resume,
            Request::Drain,
            Request::Enrol { enrolment: SecretText::new("synthetic enrolment".into()), certificate: CoreCertificate::Trusted },
            Request::Enrol { enrolment: SecretText::new("synthetic enrolment".into()), certificate: CoreCertificate::Any },
            Request::AnyCertificate,
            Request::ReadConfig,
            Request::WriteConfig { settings: Box::new(settings()) },
            Request::MakemkvKey { key: Some(SecretText::new("synthetic key".into())) },
            Request::MakemkvKey { key: None },
            Request::Identity,
            Request::Stop,
        ];
        let mut wire = Vec::new();
        for (id, r) in (1..).zip(&requests) {
            wire.extend_from_slice(&encode_request(id, r).unwrap());
        }
        for step in [1, 3, 4, 5, 4096] {
            let read: Vec<_> = read_all(&wire, step)
                .into_iter()
                .map(|f| match f {
                    Frame::Body(b) => decode_request(&b).unwrap(),
                    Frame::TooLarge(n) => panic!("{n}"),
                })
                .collect();
            assert_eq!(read, (1..).zip(requests.iter().cloned()).collect::<Vec<_>>(), "{step}");
        }
    }

    #[test]
    fn a_frame_past_the_limit_is_told_at_its_length_and_passed_over() {
        let long = MAX_FRAME + 1;
        let mut wire = u32::try_from(long).unwrap().to_be_bytes().to_vec();
        let mut head = wire.as_slice();
        assert_eq!(FrameReader::default().next(&mut head), Some(Frame::TooLarge(long as u32)), "before any of its bytes");
        wire.resize(HEAD + long, b'x');
        wire.extend_from_slice(&encode_request(9, &Request::Status).unwrap());
        for step in [1000, long, usize::MAX] {
            let read = read_all(&wire, step);
            assert!(matches!(&read[..], [Frame::TooLarge(_), Frame::Body(b)] if decode_request(b) == Ok((9, Request::Status))), "{step}");
        }
    }

    #[test]
    fn what_is_not_known_is_told_as_unknown_both_ways() {
        assert_eq!(decode_request(br#"{"id":4,"request":"later","more":{"a":1}}"#), Ok((4, Request::Unknown)));
        for bad in [&b""[..], b"[]", b"{}", br#"{"request":"status"}"#, br#"{"id":1,"request":"hello"}"#, br#"{"id":1,"request":"enrol"}"#] {
            assert_eq!(decode_request(bad), Err(ControlError::Malformed));
        }
        assert_eq!(request_id(br#"{"id":7,"request":"hello"}"#), Some(7));
        assert_eq!(request_id(b"7"), None);
        let zero = br#"{"id":1,"request":"hello","protocol":{"current":1,"min":2}}"#;
        assert_eq!(decode_request(zero), Err(ControlError::Malformed));
        assert_eq!(decode_reply(br#"{"id":4,"message":{"type":"later","a":1}}"#), Ok(Reply { id: Some(4), message: Message::Unknown }));
        assert_eq!(serde_json::from_str::<WorkerState>("\"later\"").unwrap(), WorkerState::Unknown);
        assert_eq!(serde_json::from_str::<RefusalCode>("\"CONTROL_LATER\"").unwrap(), RefusalCode::Unknown);
        assert_eq!(serde_json::from_str::<LinkCause>("\"LINK_LATER\"").unwrap(), LinkCause::Unknown);
        assert_eq!(serde_json::from_str::<ConfigCause>("\"WORKER_CONFIG_LATER\"").unwrap(), ConfigCause::Unknown);
    }

    fn listed(filters: &[&str]) -> Ffmpeg {
        let mut ffmpeg = Ffmpeg { found: true, encoders: vec!["libsvtav1".into()], ..Ffmpeg::missing(FfmpegSource::Path) };
        ffmpeg.capabilities.filters = filters.iter().map(|f| f.to_string()).collect();
        ffmpeg
    }

    /// Two devices of one family, and one family tried with none.
    fn hardware() -> Hardware {
        let probe =
            |kind, name: &str, family, device: Option<&str>, failure| HwProbe { kind, name: name.into(), family, device: device.map(Into::into), failure };
        let device = |id: &str, vendor, family| {
            let mut d = GpuDevice::new(id);
            (d.vendor, d.families) = (vendor, vec![family]);
            d
        };
        let depths = |encoder: &str, family, device: Option<&str>, bit_depths, ten_bit_failure| EncoderDepths {
            encoder: encoder.into(),
            family,
            device: device.map(Into::into),
            bit_depths,
            ten_bit_failure,
            constant_quality: false,
            quality_failure: None,
        };
        Hardware {
            devices: vec![device("gpu0", GpuVendor::Intel, HwFamily::Vaapi), device("gpu1", GpuVendor::Nvidia, HwFamily::Nvenc)],
            probes: vec![
                probe(ProbeKind::Encode, "hevc_vaapi", HwFamily::Vaapi, Some("gpu0"), None),
                probe(ProbeKind::Encode, "hevc_vaapi", HwFamily::Vaapi, Some("gpu1"), Some(ProbeFailure::ExitedNonZero)),
                probe(ProbeKind::Encode, "h264_nvenc", HwFamily::Nvenc, None, None),
                probe(ProbeKind::Decode, "av1", HwFamily::Nvenc, None, None),
            ],
            hwaccels: vec![],
            encoder_depths: vec![
                depths("hevc_vaapi", HwFamily::Vaapi, Some("gpu0"), vec![8, 10], None),
                depths("h264_nvenc", HwFamily::Nvenc, None, vec![8], Some(ProbeFailure::Timeout)),
            ],
        }
    }

    #[test]
    fn what_the_probes_found_is_told_by_codec_and_device() {
        let told = Detected::of(&listed(&[]), &hardware()).hardware;
        let short: Vec<_> = told.iter().map(|h| (h.codec, h.vendor, h.bit_depths.as_slice(), h.failure, h.ten_bit_failure)).collect();
        assert_eq!(
            short,
            [
                (DetectedCodec::Hevc, GpuVendor::Intel, &[8, 10][..], None, None),
                (DetectedCodec::Hevc, GpuVendor::Nvidia, &[], Some(ProbeFailure::ExitedNonZero), None),
                (DetectedCodec::H264, GpuVendor::Nvidia, &[8], None, Some(ProbeFailure::Timeout)),
                (DetectedCodec::Av1, GpuVendor::Nvidia, &[], None, None),
            ]
        );
    }

    #[test]
    fn a_feature_is_there_when_ffmpeg_lists_all_it_takes() {
        let states = |ffmpeg: &Ffmpeg| Detected::of(ffmpeg, &Hardware::default()).features.iter().map(|f| f.state).collect::<Vec<_>>();
        use FeatureState::{Available, Missing, Unknown};
        assert_eq!(states(&listed(&["tonemap", "zscale", "sidedata", "ocr"])), [Available, Missing, Missing]);
        assert_eq!(states(&listed(&["scale", "setpts", "ocr", "metadata"])), [Missing, Available, Missing]);
        let mut unread = listed(&[]);
        unread.capabilities.unavailable = vec![Listing::Filters];
        unread.fork = Some(ForkLevel::DISC_AND_MENU_WORK);
        assert_eq!(states(&unread), [Unknown, Unknown, Available]);
        assert_eq!(states(&Ffmpeg::missing(FfmpegSource::Path)), [Missing, Missing, Missing]);
    }

    #[test]
    fn a_status_with_all_a_probe_may_find_fits_a_frame() {
        let mut hardware = hardware();
        let long = HwProbe { name: "n".repeat(64), device: Some("d".repeat(64)), ..hardware.probes[1].clone() };
        hardware.probes = vec![long; MAX_PROBES + 1];
        let ffmpeg = Ffmpeg { encoders: vec!["e".repeat(64); MAX_ENCODERS + 1], ..listed(&[]) };
        let detected = Detected::of(&ffmpeg, &hardware);
        assert_eq!((detected.hardware.len(), detected.software_encoders.len()), (MAX_PROBES, MAX_ENCODERS));
        assert!(serde_json::to_vec(&detected).unwrap().len() < MAX_FRAME / 2);
    }

    #[test]
    fn a_worker_before_or_after_this_one_is_understood() {
        let old = r#"{"state":"ready","jobs":0,"paused":false,"draining":false,"connected":true,"worker_version":"0.1.0","link":{"current":1,"min":1}}"#;
        assert_eq!(serde_json::from_str::<WorkerStatus>(old).unwrap().detected, None);
        let newer = r#"{"hardware":[{"kind":"later","codec":"later","name":"x","family":"later","vendor":"later","failure":"later","more":1}],
            "features":[{"feature":"later","state":"later"}],"more":1}"#;
        let read: Detected = serde_json::from_str(newer).unwrap();
        assert_eq!((read.hardware[0].codec, read.hardware[0].failure), (DetectedCodec::Unknown, Some(ProbeFailure::Unknown)));
        assert_eq!(read.features, [FeatureFacts { feature: Feature::Unknown, state: FeatureState::Unknown }]);
    }

    #[test]
    fn a_reply_round_trips() {
        let status = WorkerStatus {
            state: WorkerState::Refused,
            jobs: 1,
            paused: true,
            draining: false,
            connected: false,
            worker_version: Semver::this_build(),
            link: ProtocolRange::OURS,
            core: Some(CoreFacts { address: "core.test:4500".into(), link: Some(ProtocolRange::OURS) }),
            link_error: Some(LinkCause::Known(ErrorKind::TokenUsed)),
            exit_code: Some(ExitReason::Refused.code()),
            problems: vec![ProblemCode::FfmpegMissing],
            optical: Some(OpticalFacts {
                drives: vec![DriveFacts { id: "d1".into(), state: DriveState::Ready, formats: vec![DiscFormat::Dvd] }],
                makemkv: Some(MakeMkvFacts {
                    version: None,
                    ready: true,
                    missing: ReaderMissing::None,
                    registration: Some(Registration::Worker),
                    key_unused: true,
                }),
            }),
            optical_on: true,
            ffmpeg: Some(FfmpegFacts { found: true, version: Some("ffmpeg version 8.0".into()), release: None, fork: None, source: FfmpegSource::Bundled }),
            makemkv_key: Some(MakeMkvKeyFacts { taken: true, held: false }),
            detected: Some(Detected::of(&listed(&["zscale", "tonemap", "sidedata"]), &hardware())),
        };
        assert_eq!(status.exit_reason(), Some(ExitReason::Refused));
        let messages = [
            Message::Hello { protocol: CONTROL_PROTOCOL, speaks: 1, worker_version: Semver::this_build() },
            Message::Status { status: Box::new(status) },
            Message::Done,
            Message::Identity { key: "0f".repeat(32) },
            Message::Config { settings: Box::new(settings()) },
            Message::ConfigWritten { changed: vec![ConfigChange { key: ConfigKey::ScratchPath, takes_effect: TakesEffect::NextStart }] },
            Message::Refused { refusal: Refusal { link: Some(LinkCause::Known(ErrorKind::Io)), ..RefusalCode::EnrolmentFailed.into() } },
        ];
        for message in messages {
            let reply = Reply { id: Some(3), message };
            assert_eq!(decode_reply(body(&encode_reply(&reply).unwrap())), Ok(reply));
        }
    }

    #[test]
    fn refusal_codes_are_distinct_and_look_like_codes() {
        let mut seen = std::collections::HashSet::new();
        for code in RefusalCode::ALL {
            let wire = serde_json::to_string(code).unwrap();
            let bare = wire.trim_matches('"');
            assert!(bare.starts_with("CONTROL_") && bare.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'), "{wire}");
            assert_eq!(serde_json::from_str::<RefusalCode>(&wire).unwrap(), *code);
            assert!(seen.insert(wire));
        }
        // No cause of a link error is written as the unknown one.
        assert!(ErrorKind::from_code(UNKNOWN_CAUSE).is_none());
    }

    #[test]
    fn a_key_that_is_no_setting_keeps_its_name_and_never_its_value() {
        let s: ConfigSettings = serde_json::from_str(r#"{"name":"box","makemkv_key":"synthetic-secret","zz":1,"nice":null}"#).unwrap();
        assert_eq!(s, ConfigSettings { name: Some("box".into()), stranger: Some("makemkv_key".into()), ..Default::default() });
        assert!(!format!("{s:?}").contains("synthetic-secret"));
        let s: ConfigSettings = serde_json::from_str(r#"{"version":1}"#).unwrap();
        assert_eq!(s.stranger.as_deref(), Some("version"));
    }

    /// An enrolment from a program that knows no choice of certificate, and
    /// one to a worker that does not either.
    #[test]
    fn an_enrolment_without_a_word_on_the_certificate_takes_a_trusted_one() {
        let (_, read) = decode_request(br#"{"id":1,"request":"enrol","enrolment":"e"}"#).unwrap();
        let trusted = Request::Enrol { enrolment: SecretText::new("e".into()), certificate: CoreCertificate::Trusted };
        assert_eq!(read, trusted);
        let sent = |r: &Request| String::from_utf8(encode_request(1, r).unwrap()[HEAD..].to_vec()).unwrap();
        assert_eq!(sent(&trusted), r#"{"id":1,"request":"enrol","enrolment":"e"}"#);
        let any = Request::Enrol { enrolment: SecretText::new("e".into()), certificate: CoreCertificate::Any };
        assert_eq!(sent(&any), r#"{"id":1,"request":"enrol","enrolment":"e","any_certificate":true}"#);
    }

    #[test]
    fn the_enrolment_string_is_never_shown() {
        let r = Request::Enrol { enrolment: SecretText::new("synthetic-enrolment".into()), certificate: CoreCertificate::Trusted };
        assert!(!format!("{r:?}").contains("synthetic"));
        let e = decode_request(br#"{"id":1,"request":"enrol","enrolment":["synthetic-enrolment"]}"#).unwrap_err();
        assert!(!format!("{e} {e:?}").contains("synthetic"));
    }
}
