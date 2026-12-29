//! Link errors. Every condition a caller tells apart is an [`ErrorKind`]
//! with a stable code; the detail text beside it is for people only.

use std::fmt;
use std::io;

use crate::version::ProtocolRange;

/// Stable reason codes. A released code is never renamed or reused.
pub mod codes {
    /// The enrolment token is not one the core issued.
    pub const TOKEN_UNKNOWN: &str = "LINK_TOKEN_UNKNOWN";
    /// The enrolment token was already used by another worker key.
    pub const TOKEN_USED: &str = "LINK_TOKEN_USED";
    /// The enrolment token expired.
    pub const TOKEN_EXPIRED: &str = "LINK_TOKEN_EXPIRED";
    /// The worker was revoked. Sent only after the worker's signature checked out.
    pub const WORKER_REVOKED: &str = "LINK_WORKER_REVOKED";
    /// The worker key is not enrolled, or its signature did not verify.
    pub const WORKER_UNKNOWN: &str = "LINK_WORKER_UNKNOWN";
    /// A signature of an enrolling worker did not verify.
    pub const SIGNATURE: &str = "LINK_SIGNATURE";
    /// The core's key does not match the enrolment fingerprint.
    pub const CORE_FINGERPRINT: &str = "LINK_CORE_FINGERPRINT";
    /// The core's key is not the one pinned at enrolment.
    pub const CORE_KEY_CHANGED: &str = "LINK_CORE_KEY_CHANGED";
    /// The core is at its limit of handshakes in progress; try again later.
    pub const BUSY: &str = "LINK_BUSY";
    /// The worker speaks only link protocols older than the core's minimum.
    pub const PROTOCOL_TOO_OLD: &str = "LINK_PROTOCOL_TOO_OLD";
    /// The worker speaks only link protocols newer than the core's current one.
    pub const PROTOCOL_TOO_NEW: &str = "LINK_PROTOCOL_TOO_NEW";
    /// Malformed or unexpected link data, or a refusal that was not signed
    /// by the pinned core.
    pub const PROTOCOL: &str = "LINK_PROTOCOL";
    /// The handshake did not finish in time.
    pub const TIMEOUT: &str = "LINK_TIMEOUT";
    /// Transport failure.
    pub const IO: &str = "LINK_IO";
    /// A pushed message's JSON part is larger than the link allows.
    pub const PUSH_JSON_TOO_LARGE: &str = "LINK_PUSH_JSON_TOO_LARGE";
    /// A pushed message's attachment is larger than the link allows.
    pub const PUSH_ATTACHMENT_TOO_LARGE: &str = "LINK_PUSH_ATTACHMENT_TOO_LARGE";
    /// A pushed message did not decode.
    pub const PUSH_MALFORMED: &str = "LINK_PUSH_MALFORMED";
    /// A request or response body is larger than its bound.
    pub const BODY_TOO_LARGE: &str = "LINK_BODY_TOO_LARGE";
    /// An h2 stream failed or closed early.
    pub const STREAM: &str = "LINK_STREAM";
    /// A log record, or one of its parts, is larger than the link allows.
    pub const LOG_RECORD_TOO_LARGE: &str = "LINK_LOG_RECORD_TOO_LARGE";
    /// A log batch holds more records or bytes than the link allows.
    pub const LOG_BATCH_TOO_LARGE: &str = "LINK_LOG_BATCH_TOO_LARGE";
    /// The worker sent log batches faster than the link allows.
    pub const LOG_RATE: &str = "LINK_LOG_RATE";
    /// A check-in or heartbeat breaks one of its bounds.
    pub const CHECKIN_INVALID: &str = "LINK_CHECKIN_INVALID";
    /// Text from the peer (a worker name, a log record, a check-in field)
    /// holds a control or bidirectional-format character.
    pub const TEXT_UNPRINTABLE: &str = "LINK_TEXT_UNPRINTABLE";
    /// A pass report or upload finish breaks one of its bounds.
    pub const REPORT_INVALID: &str = "LINK_REPORT_INVALID";
    /// A request names a job, source, target or run that the
    /// authenticated worker does not hold a lease for.
    pub const LEASE_UNKNOWN: &str = "LINK_LEASE_UNKNOWN";
    /// An upload block is outside the window after the bytes
    /// received so far, or overlaps bytes already received.
    pub const UPLOAD_OFFSET: &str = "LINK_UPLOAD_OFFSET";
    /// An upload would pass the bytes allowed for its target, job
    /// or worker, or the blocks or targets a job may hold.
    pub const UPLOAD_QUOTA: &str = "LINK_UPLOAD_QUOTA";
    /// An upload's finish does not match what was received: a gap,
    /// another size, or another CRC64-NVMe.
    pub const UPLOAD_MISMATCH: &str = "LINK_UPLOAD_MISMATCH";
    /// A finish for a target already committed at the same size: the
    /// worker resent it after its answer was lost. The output stands.
    pub const UPLOAD_COMMITTED: &str = "LINK_UPLOAD_COMMITTED";
    /// The core holds as many log bytes for this worker as it keeps.
    pub const LOG_QUOTA: &str = "LINK_LOG_QUOTA";
    /// A check-in claims a worker version or protocol range other
    /// than the one its handshake proved.
    pub const CHECKIN_MISMATCH: &str = "LINK_CHECKIN_MISMATCH";
    /// A notice the worker sent up the control stream did not decode or
    /// breaks one of its bounds.
    pub const NOTICE_INVALID: &str = "LINK_NOTICE_INVALID";
    /// A chunk of a disc file is not what its hash says, as it arrived or as
    /// it was read back from the core's disk. Sent alone again.
    pub const CHUNK_MISMATCH: &str = "LINK_CHUNK_MISMATCH";
    /// A finish for a file sent in chunks some of which the core does not
    /// hold: the worker asks which and sends them.
    pub const UPLOAD_INCOMPLETE: &str = "LINK_UPLOAD_INCOMPLETE";
    /// The disk a core keeps a disc's files on is full. The worker keeps
    /// the read, tries once more when its reader has ended, and otherwise ends
    /// with this cause and leaves the rest to the next run.
    pub const STORE_FULL: &str = "LINK_STORE_FULL";
    /// The core could not read or write a disc's files on its own disk, for
    /// another reason than room. The worker does as for a full one.
    pub const STORE_FAILED: &str = "LINK_STORE_FAILED";
    /// The core's web address answered, but not by opening the link's
    /// WebSocket: another status, a redirect, or something that is no HTTP
    /// upgrade.
    pub const UPGRADE_REFUSED: &str = "LINK_UPGRADE_REFUSED";
    /// A WebSocket opened at the core's web address, but not for the link's
    /// subprotocol.
    pub const SUBPROTOCOL: &str = "LINK_SUBPROTOCOL";
    /// No TLS connection to the core's web address could be made, for another
    /// reason than its certificate.
    pub const TLS: &str = "LINK_TLS";
    /// The certificate at the core's web address is not one this host trusts
    /// for that name.
    pub const TLS_CERTIFICATE: &str = "LINK_TLS_CERTIFICATE";

    pub const ALL: &[&str] = &[
        TOKEN_UNKNOWN,
        TOKEN_USED,
        TOKEN_EXPIRED,
        WORKER_REVOKED,
        WORKER_UNKNOWN,
        SIGNATURE,
        CORE_FINGERPRINT,
        CORE_KEY_CHANGED,
        BUSY,
        PROTOCOL_TOO_OLD,
        PROTOCOL_TOO_NEW,
        PROTOCOL,
        TIMEOUT,
        IO,
        PUSH_JSON_TOO_LARGE,
        PUSH_ATTACHMENT_TOO_LARGE,
        PUSH_MALFORMED,
        BODY_TOO_LARGE,
        STREAM,
        LOG_RECORD_TOO_LARGE,
        LOG_BATCH_TOO_LARGE,
        LOG_RATE,
        CHECKIN_INVALID,
        TEXT_UNPRINTABLE,
        REPORT_INVALID,
        LEASE_UNKNOWN,
        UPLOAD_OFFSET,
        UPLOAD_QUOTA,
        UPLOAD_MISMATCH,
        UPLOAD_COMMITTED,
        LOG_QUOTA,
        CHECKIN_MISMATCH,
        NOTICE_INVALID,
        CHUNK_MISMATCH,
        UPLOAD_INCOMPLETE,
        STORE_FULL,
        STORE_FAILED,
        UPGRADE_REFUSED,
        SUBPROTOCOL,
        TLS,
        TLS_CERTIFICATE,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    TokenUnknown,
    TokenUsed,
    TokenExpired,
    WorkerRevoked,
    WorkerUnknown,
    Signature,
    CoreFingerprint,
    CoreKeyChanged,
    Busy,
    ProtocolTooOld,
    ProtocolTooNew,
    Protocol,
    Timeout,
    Io,
    PushJsonTooLarge,
    PushAttachmentTooLarge,
    PushMalformed,
    BodyTooLarge,
    Stream,
    LogRecordTooLarge,
    LogBatchTooLarge,
    LogRate,
    CheckinInvalid,
    TextUnprintable,
    ReportInvalid,
    LeaseUnknown,
    UploadOffset,
    UploadQuota,
    UploadMismatch,
    UploadCommitted,
    LogQuota,
    CheckinMismatch,
    NoticeInvalid,
    ChunkMismatch,
    UploadIncomplete,
    StoreFull,
    StoreFailed,
    UpgradeRefused,
    Subprotocol,
    Tls,
    TlsCertificate,
}

impl ErrorKind {
    pub const ALL: &[ErrorKind] = &[
        Self::TokenUnknown,
        Self::TokenUsed,
        Self::TokenExpired,
        Self::WorkerRevoked,
        Self::WorkerUnknown,
        Self::Signature,
        Self::CoreFingerprint,
        Self::CoreKeyChanged,
        Self::Busy,
        Self::ProtocolTooOld,
        Self::ProtocolTooNew,
        Self::Protocol,
        Self::Timeout,
        Self::Io,
        Self::PushJsonTooLarge,
        Self::PushAttachmentTooLarge,
        Self::PushMalformed,
        Self::BodyTooLarge,
        Self::Stream,
        Self::LogRecordTooLarge,
        Self::LogBatchTooLarge,
        Self::LogRate,
        Self::CheckinInvalid,
        Self::TextUnprintable,
        Self::ReportInvalid,
        Self::LeaseUnknown,
        Self::UploadOffset,
        Self::UploadQuota,
        Self::UploadMismatch,
        Self::UploadCommitted,
        Self::LogQuota,
        Self::CheckinMismatch,
        Self::NoticeInvalid,
        Self::ChunkMismatch,
        Self::UploadIncomplete,
        Self::StoreFull,
        Self::StoreFailed,
        Self::UpgradeRefused,
        Self::Subprotocol,
        Self::Tls,
        Self::TlsCertificate,
    ];

    pub fn code(self) -> &'static str {
        use codes::*;
        match self {
            Self::TokenUnknown => TOKEN_UNKNOWN,
            Self::TokenUsed => TOKEN_USED,
            Self::TokenExpired => TOKEN_EXPIRED,
            Self::WorkerRevoked => WORKER_REVOKED,
            Self::WorkerUnknown => WORKER_UNKNOWN,
            Self::Signature => SIGNATURE,
            Self::CoreFingerprint => CORE_FINGERPRINT,
            Self::CoreKeyChanged => CORE_KEY_CHANGED,
            Self::Busy => BUSY,
            Self::ProtocolTooOld => PROTOCOL_TOO_OLD,
            Self::ProtocolTooNew => PROTOCOL_TOO_NEW,
            Self::Protocol => PROTOCOL,
            Self::Timeout => TIMEOUT,
            Self::Io => IO,
            Self::PushJsonTooLarge => PUSH_JSON_TOO_LARGE,
            Self::PushAttachmentTooLarge => PUSH_ATTACHMENT_TOO_LARGE,
            Self::PushMalformed => PUSH_MALFORMED,
            Self::BodyTooLarge => BODY_TOO_LARGE,
            Self::Stream => STREAM,
            Self::LogRecordTooLarge => LOG_RECORD_TOO_LARGE,
            Self::LogBatchTooLarge => LOG_BATCH_TOO_LARGE,
            Self::LogRate => LOG_RATE,
            Self::CheckinInvalid => CHECKIN_INVALID,
            Self::TextUnprintable => TEXT_UNPRINTABLE,
            Self::ReportInvalid => REPORT_INVALID,
            Self::LeaseUnknown => LEASE_UNKNOWN,
            Self::UploadOffset => UPLOAD_OFFSET,
            Self::UploadQuota => UPLOAD_QUOTA,
            Self::UploadMismatch => UPLOAD_MISMATCH,
            Self::UploadCommitted => UPLOAD_COMMITTED,
            Self::LogQuota => LOG_QUOTA,
            Self::CheckinMismatch => CHECKIN_MISMATCH,
            Self::NoticeInvalid => NOTICE_INVALID,
            Self::ChunkMismatch => CHUNK_MISMATCH,
            Self::UploadIncomplete => UPLOAD_INCOMPLETE,
            Self::StoreFull => STORE_FULL,
            Self::StoreFailed => STORE_FAILED,
            Self::UpgradeRefused => UPGRADE_REFUSED,
            Self::Subprotocol => SUBPROTOCOL,
            Self::Tls => TLS,
            Self::TlsCertificate => TLS_CERTIFICATE,
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|k| k.code() == code)
    }

    /// Codes the core may send as a refusal (signed in the hello stage,
    /// inside the authenticated record stream after it).
    pub fn is_refusal_code(self) -> bool {
        matches!(
            self,
            Self::TokenUnknown
                | Self::TokenUsed
                | Self::TokenExpired
                | Self::WorkerRevoked
                | Self::WorkerUnknown
                | Self::Signature
                | Self::Busy
                | Self::ProtocolTooOld
                | Self::ProtocolTooNew
        )
    }

    /// A decision redialling will not change: the worker stops. Everything
    /// else (transport, timeouts, a busy core, a protocol mismatch that an
    /// upgrade of either side resolves, unsigned refusals) is retried.
    pub fn is_final(self) -> bool {
        matches!(
            self,
            Self::TokenUnknown
                | Self::TokenUsed
                | Self::TokenExpired
                | Self::WorkerRevoked
                | Self::WorkerUnknown
                | Self::Signature
                | Self::CoreFingerprint
                | Self::CoreKeyChanged
        )
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// The protocol ranges of a handshake refused for its versions
/// ([`ErrorKind::ProtocolTooOld`] or [`ErrorKind::ProtocolTooNew`]; the kind
/// says which side is behind, the worker for `ProtocolTooOld`). `ours` is
/// the range of the side holding the error, `peer` the other side's, as
/// its hello or its refusal carried it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolMismatch {
    pub ours: ProtocolRange,
    pub peer: ProtocolRange,
}

#[derive(Debug, Clone)]
pub struct LinkError {
    kind: ErrorKind,
    detail: String,
    protocol: Option<ProtocolMismatch>,
    http_status: Option<u16>,
}

impl LinkError {
    pub fn new(kind: ErrorKind, detail: impl Into<String>) -> Self {
        Self { kind, detail: detail.into(), protocol: None, http_status: None }
    }

    /// An error of `kind` that also carries both protocol ranges.
    pub fn with_protocol(kind: ErrorKind, detail: impl Into<String>, ours: ProtocolRange, peer: ProtocolRange) -> Self {
        Self { kind, detail: detail.into(), protocol: Some(ProtocolMismatch { ours, peer }), http_status: None }
    }

    /// The core's web address answered the upgrade with `status`.
    pub fn upgrade_refused(status: u16) -> Self {
        let detail = format!("the web address answered with status {status} instead of opening the link");
        Self { kind: ErrorKind::UpgradeRefused, detail, protocol: None, http_status: Some(status) }
    }

    /// The HTTP status an upgrade was refused with, when it was an HTTP
    /// answer that refused it.
    pub fn http_status(&self) -> Option<u16> {
        self.http_status
    }

    /// Both protocol ranges, for a handshake refused for its versions.
    pub fn protocol(&self) -> Option<ProtocolMismatch> {
        self.protocol
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    pub fn code(&self) -> &'static str {
        self.kind.code()
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }

    pub fn is_final(&self) -> bool {
        self.kind.is_final()
    }
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.code(), self.detail)
    }
}

impl std::error::Error for LinkError {}

impl From<io::Error> for LinkError {
    /// The [`LinkError`] a carrier put inside `e`, else a transport failure.
    fn from(e: io::Error) -> Self {
        match e.get_ref().and_then(|inner| inner.downcast_ref::<LinkError>()) {
            Some(cause) => cause.clone(),
            None => Self::new(ErrorKind::Io, e.to_string()),
        }
    }
}

#[cfg(feature = "transport")]
impl From<h2::Error> for LinkError {
    fn from(e: h2::Error) -> Self {
        if e.is_io() { Self::new(ErrorKind::Io, e.to_string()) } else { Self::new(ErrorKind::Stream, e.to_string()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_distinct_area_prefixed_and_round_trip() {
        let mut all = codes::ALL.to_vec();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), codes::ALL.len());
        assert_eq!(ErrorKind::ALL.len(), codes::ALL.len());
        for k in ErrorKind::ALL {
            assert!(k.code().starts_with("LINK_") && k.code().chars().all(|c| c.is_ascii_uppercase() || c == '_'), "{k}");
            assert_eq!(ErrorKind::from_code(k.code()), Some(*k));
            assert!(codes::ALL.contains(&k.code()));
        }
        assert_eq!(ErrorKind::from_code("LINK_SOMETHING_ELSE"), None);
    }

    #[test]
    fn transport_trouble_and_version_mismatches_are_never_final() {
        for k in [
            ErrorKind::Io,
            ErrorKind::Timeout,
            ErrorKind::Protocol,
            ErrorKind::Busy,
            ErrorKind::Stream,
            ErrorKind::ProtocolTooOld,
            ErrorKind::ProtocolTooNew,
            ErrorKind::UpgradeRefused,
            ErrorKind::Subprotocol,
            ErrorKind::Tls,
            ErrorKind::TlsCertificate,
        ] {
            assert!(!k.is_final(), "{k}");
            assert!(!k.is_refusal_code() || matches!(k, ErrorKind::Busy | ErrorKind::ProtocolTooOld | ErrorKind::ProtocolTooNew), "{k}");
        }
    }

    #[test]
    fn a_coded_cause_inside_an_io_error_keeps_its_code() {
        let e = io::Error::new(io::ErrorKind::InvalidData, LinkError::upgrade_refused(502));
        let e = LinkError::from(e);
        assert_eq!((e.kind(), e.http_status()), (ErrorKind::UpgradeRefused, Some(502)));
        assert_eq!(LinkError::from(io::Error::from(io::ErrorKind::BrokenPipe)).kind(), ErrorKind::Io);
    }
}
