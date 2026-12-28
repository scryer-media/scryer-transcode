//! Versions: the link protocol a peer speaks, the worker build, and what the
//! core makes of them.
//!
//! Every version fact is a typed field; nothing is read back out of a
//! string meant for people. The worker only reports its own version. Which
//! release is the latest is the core's knowledge (it reads this repository's
//! releases), so "needs an upgrade" is judged by the core with [`judge`].
//! The protocol minimum is enforced by both sides in the handshake.
//!
//! Forward compatibility of every JSON message on the link: a reader
//! ignores object fields it does not know, a field added later carries a
//! default (`#[serde(default)]`) so an older writer's message still
//! decodes, and every enum has an `Unknown` (or `Other`) variant that a
//! value from a newer peer decodes to. Adding fields or enum values is
//! therefore compatible; removing or retyping a field needs a new protocol
//! version.

use std::cmp::Ordering;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::{ErrorKind, LinkError};

/// The link protocol this build speaks.
pub const PROTOCOL_VERSION: u32 = 1;
/// The oldest link protocol this build still accepts from a peer.
pub const MIN_PROTOCOL_VERSION: u32 = 1;

/// The protocols one side speaks: `min..=current`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolRange {
    pub current: u32,
    pub min: u32,
}

impl ProtocolRange {
    /// This build's range.
    pub const OURS: ProtocolRange = ProtocolRange { current: PROTOCOL_VERSION, min: MIN_PROTOCOL_VERSION };

    pub fn to_bytes(self) -> [u8; 8] {
        let mut b = [0u8; 8];
        b[..4].copy_from_slice(&self.current.to_be_bytes());
        b[4..].copy_from_slice(&self.min.to_be_bytes());
        b
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        let b: [u8; 8] = b.try_into().ok()?;
        let current = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        let min = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
        let r = Self { current, min };
        r.is_valid().then_some(r)
    }

    /// `1 <= min <= current`.
    pub fn is_valid(self) -> bool {
        self.min >= 1 && self.min <= self.current
    }
}

/// The protocol both sides speak on this connection, or why there is none,
/// from `ours`' point of view: [`ErrorKind::ProtocolTooOld`] when the
/// peer's current protocol is below our minimum, [`ErrorKind::ProtocolTooNew`]
/// when its minimum is above our current one.
pub fn negotiate(ours: ProtocolRange, theirs: ProtocolRange) -> Result<u32, ErrorKind> {
    if theirs.current < ours.min {
        return Err(ErrorKind::ProtocolTooOld);
    }
    if theirs.min > ours.current {
        return Err(ErrorKind::ProtocolTooNew);
    }
    Ok(ours.current.min(theirs.current))
}

/// A semantic version (`1.4.0`, `1.5.0-rc.1`). Build metadata is refused.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Semver {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    /// Pre-release identifiers, dot separated, without the `-`.
    pub pre: Option<String>,
}

/// Longest version string accepted.
pub const MAX_VERSION_LEN: usize = 64;

impl Semver {
    pub fn parse(s: &str) -> Option<Self> {
        if s.is_empty() || s.len() > MAX_VERSION_LEN {
            return None;
        }
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (s, None),
        };
        let num = |x: &str| -> Option<u64> {
            if x.is_empty() || (x.len() > 1 && x.starts_with('0')) || !x.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            x.parse().ok()
        };
        let mut it = core.split('.');
        let (major, minor, patch) = (num(it.next()?)?, num(it.next()?)?, num(it.next()?)?);
        if it.next().is_some() {
            return None;
        }
        // A numeric identifier has no leading zero, as the main numbers have
        // none: `01` and `1` would order as equal and not be equal.
        let padded = |id: &str| id.len() > 1 && id.starts_with('0') && id.bytes().all(|b| b.is_ascii_digit());
        if let Some(p) = pre
            && p.split('.').any(|id| id.is_empty() || padded(id) || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        {
            return None;
        }
        Some(Self { major, minor, patch, pre: pre.map(str::to_string) })
    }

    /// The version of this build (`CARGO_PKG_VERSION` of the link crate,
    /// which the workspace keeps equal to the worker's).
    pub fn this_build() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("the package version is a semantic version")
    }
}

impl Ord for Semver {
    fn cmp(&self, o: &Self) -> Ordering {
        (self.major, self.minor, self.patch).cmp(&(o.major, o.minor, o.patch)).then_with(|| match (&self.pre, &o.pre) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(a), Some(b)) => {
                // Identifier by identifier: numbers numerically and below
                // text; a shorter list that is a prefix is lower.
                let (mut x, mut y) = (a.split('.'), b.split('.'));
                loop {
                    match (x.next(), y.next()) {
                        (None, None) => return Ordering::Equal,
                        (None, Some(_)) => return Ordering::Less,
                        (Some(_), None) => return Ordering::Greater,
                        (Some(p), Some(q)) => {
                            let ord = match (p.parse::<u64>(), q.parse::<u64>()) {
                                (Ok(m), Ok(n)) => m.cmp(&n),
                                (Ok(_), Err(_)) => Ordering::Less,
                                (Err(_), Ok(_)) => Ordering::Greater,
                                (Err(_), Err(_)) => p.cmp(q),
                            };
                            if ord != Ordering::Equal {
                                return ord;
                            }
                        }
                    }
                }
            }
        })
    }
}

impl PartialOrd for Semver {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

impl fmt::Display for Semver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(p) = &self.pre {
            write!(f, "-{p}")?;
        }
        Ok(())
    }
}

impl Serialize for Semver {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Semver {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Semver::parse(&s).ok_or_else(|| serde::de::Error::custom("not a semantic version"))
    }
}

pub use scryer_transcode_command::Os;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arch {
    X86_64,
    Aarch64,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Platform {
    pub os: Os,
    pub arch: Arch,
}

impl Platform {
    /// The platform this build was compiled for.
    pub fn this_build() -> Self {
        let os = Os::this_build();
        let arch = match std::env::consts::ARCH {
            "x86_64" => Arch::X86_64,
            "aarch64" => Arch::Aarch64,
            _ => Arch::Unknown,
        };
        Self { os, arch }
    }
}

/// How the worker was distributed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Distribution {
    /// The all-in-one container: worker, ffmpeg and GPU user-space libraries.
    Container,
    /// The standalone binary with an ffmpeg the operator provides.
    Standalone,
    #[serde(other)]
    Unknown,
}

/// The facts the hello carries beside the protocol range: enough for the
/// core to judge the worker before anything else is exchanged. Everything
/// else travels in the check-in right after the handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloFacts {
    pub worker_version: Semver,
    pub platform: Platform,
    pub distribution: Distribution,
}

/// Largest encoded [`HelloFacts`].
pub const MAX_HELLO_FACTS: usize = 1024;

impl HelloFacts {
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("hello facts serialise")
    }

    pub fn decode(b: &[u8]) -> Result<Self, LinkError> {
        if b.len() > MAX_HELLO_FACTS {
            return Err(LinkError::new(ErrorKind::Protocol, format!("hello facts of {} bytes", b.len())));
        }
        serde_json::from_slice(b).map_err(|e| LinkError::new(ErrorKind::Protocol, e.to_string()))
    }
}

/// Stable codes of [`Compat`].
pub mod codes {
    /// The worker runs the latest release the core knows of.
    pub const WORKER_CURRENT: &str = "LINK_WORKER_CURRENT";
    /// The worker is used but should be upgraded.
    pub const WORKER_BEHIND: &str = "LINK_WORKER_BEHIND";
    pub const ALL: &[&str] = &[WORKER_CURRENT, WORKER_BEHIND];
}

/// Why a worker counts as behind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "behind", rename_all = "snake_case")]
pub enum Behind {
    /// Its build is older than the latest release the core knows of.
    WorkerVersion { latest: Semver },
    /// It speaks an older protocol than the core's current one.
    Protocol { core: u32 },
}

/// What the core makes of a worker's versions. The same function judges
/// the handshake and every check-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Compat {
    Compatible,
    /// Used, and marked as needing an upgrade.
    Behind(Vec<Behind>),
    /// Not used. The kind is [`ErrorKind::ProtocolTooOld`] or
    /// [`ErrorKind::ProtocolTooNew`]; the handshake sends it as a signed
    /// refusal that does not stop the worker for good.
    Refused(ErrorKind),
}

impl Compat {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Compatible => codes::WORKER_CURRENT,
            Self::Behind(_) => codes::WORKER_BEHIND,
            Self::Refused(k) => k.code(),
        }
    }
}

/// Judge a worker. `core` is the core's protocol range; `latest` is the
/// latest worker release the core knows of, or `None` when it has not
/// learnt one (the worker is then judged on its protocol alone).
pub fn judge(worker_protocol: ProtocolRange, worker_version: &Semver, core: ProtocolRange, latest: Option<&Semver>) -> Compat {
    if let Err(kind) = negotiate(core, worker_protocol) {
        return Compat::Refused(kind);
    }
    let mut behind = Vec::new();
    if let Some(latest) = latest
        && worker_version < latest
    {
        behind.push(Behind::WorkerVersion { latest: latest.clone() });
    }
    if worker_protocol.current < core.current {
        behind.push(Behind::Protocol { core: core.current });
    }
    if behind.is_empty() { Compat::Compatible } else { Compat::Behind(behind) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Semver {
        Semver::parse(s).unwrap()
    }

    fn r(current: u32, min: u32) -> ProtocolRange {
        ProtocolRange { current, min }
    }

    #[test]
    fn versions_parse_strictly_and_order_by_semver() {
        for bad in ["", "1", "1.2", "1.2.3.4", "01.2.3", "1.2.3-", "1.2.3+build", "1.2.x", "1.2.3-a..b", "v1.2.3", "1.2.3-01", "1.2.3-rc.00", "1.2.3-0.01.a"] {
            assert_eq!(Semver::parse(bad), None, "{bad}");
        }
        let order = ["0.9.9", "1.0.0-alpha", "1.0.0-alpha.1", "1.0.0-alpha.beta", "1.0.0-beta.2", "1.0.0-beta.11", "1.0.0-rc.1", "1.0.0", "1.0.1", "1.10.0"];
        for w in order.windows(2) {
            assert!(v(w[0]) < v(w[1]), "{} < {}", w[0], w[1]);
        }
        // Two accepted forms order as equal only when they are equal. A
        // leading zero is refused in a number alone, not in text.
        let forms = ["1.0.0-0", "1.0.0-1", "1.0.0-10", "1.0.0-0a", "1.0.0-01a", "1.0.0-0-1", "1.0.0-1.0", "1.0.0-a.0", "1.0.0"];
        for a in forms {
            for b in forms {
                assert_eq!(v(a).cmp(&v(b)) == Ordering::Equal, v(a) == v(b), "{a} and {b}");
            }
        }
        assert_eq!(v("1.0.0-rc.1").to_string(), "1.0.0-rc.1");
        assert_eq!(serde_json::to_string(&v("2.3.4")).unwrap(), "\"2.3.4\"");
        assert_eq!(Semver::this_build().to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn protocol_ranges_negotiate_the_newest_shared_version() {
        assert_eq!(negotiate(r(3, 2), r(2, 1)), Ok(2));
        assert_eq!(negotiate(r(3, 2), r(5, 3)), Ok(3));
        assert_eq!(negotiate(r(3, 2), r(1, 1)), Err(ErrorKind::ProtocolTooOld));
        assert_eq!(negotiate(r(3, 2), r(6, 4)), Err(ErrorKind::ProtocolTooNew));
        assert_eq!(ProtocolRange::from_bytes(&r(3, 2).to_bytes()), Some(r(3, 2)));
        assert_eq!(ProtocolRange::from_bytes(&r(2, 3).to_bytes()), None, "min above current");
        assert_eq!(ProtocolRange::from_bytes(&r(0, 0).to_bytes()), None);
        assert_eq!(ProtocolRange::from_bytes(&[0; 7]), None);
        const { assert!(MIN_PROTOCOL_VERSION <= PROTOCOL_VERSION) };
    }

    #[test]
    fn compatible() {
        let core = r(3, 2);
        assert_eq!(judge(r(3, 2), &v("1.4.0"), core, Some(&v("1.4.0"))), Compat::Compatible);
        // Newer than anything the core knows of, and speaking a newer
        // protocol that still overlaps: used as is.
        assert_eq!(judge(r(4, 3), &v("1.5.0"), core, Some(&v("1.4.0"))), Compat::Compatible);
        // No latest release known: judged on the protocol alone.
        assert_eq!(judge(r(3, 1), &v("0.1.0"), core, None), Compat::Compatible);
        assert_eq!(Compat::Compatible.code(), codes::WORKER_CURRENT);
    }

    #[test]
    fn compatible_but_behind() {
        let core = r(3, 2);
        let latest = v("1.4.0");
        assert_eq!(judge(r(3, 2), &v("1.4.0-rc.1"), core, Some(&latest)), Compat::Behind(vec![Behind::WorkerVersion { latest: latest.clone() }]));
        assert_eq!(judge(r(2, 1), &v("1.4.0"), core, Some(&latest)), Compat::Behind(vec![Behind::Protocol { core: 3 }]));
        let both = judge(r(2, 2), &v("1.0.0"), core, Some(&latest));
        assert_eq!(both, Compat::Behind(vec![Behind::WorkerVersion { latest }, Behind::Protocol { core: 3 }]));
        assert_eq!(both.code(), codes::WORKER_BEHIND);
    }

    #[test]
    fn refused_with_a_stable_non_final_code() {
        let core = r(3, 2);
        let old = judge(r(1, 1), &v("9.0.0"), core, None);
        assert_eq!(old, Compat::Refused(ErrorKind::ProtocolTooOld));
        assert_eq!(old.code(), "LINK_PROTOCOL_TOO_OLD");
        let new = judge(r(9, 4), &v("9.0.0"), core, None);
        assert_eq!(new, Compat::Refused(ErrorKind::ProtocolTooNew));
        assert_eq!(new.code(), "LINK_PROTOCOL_TOO_NEW");
        for k in [ErrorKind::ProtocolTooOld, ErrorKind::ProtocolTooNew] {
            assert!(k.is_refusal_code() && !k.is_final(), "{k}");
        }
    }

    #[test]
    fn hello_facts_from_a_newer_peer_decode_with_unknown_parts_ignored() {
        let newer = br#"{"worker_version":"2.0.0","platform":{"os":"plan9","arch":"riscv64","endianness":"little"},
            "distribution":"appliance","field_from_the_future":{"a":[1,2]}}"#;
        let f = HelloFacts::decode(newer).unwrap();
        assert_eq!(f.platform, Platform { os: Os::Unknown, arch: Arch::Unknown });
        assert_eq!(f.distribution, Distribution::Unknown);
        let mine = HelloFacts { worker_version: Semver::this_build(), platform: Platform::this_build(), distribution: Distribution::Standalone };
        assert_eq!(HelloFacts::decode(&mine.encode()).unwrap(), mine);
        assert!(mine.encode().len() <= MAX_HELLO_FACTS);
        assert!(HelloFacts::decode(&vec![b' '; MAX_HELLO_FACTS + 1]).is_err());
        assert!(HelloFacts::decode(br#"{"worker_version":"1.0","platform":{"os":"linux","arch":"x86_64"},"distribution":"container"}"#).is_err());
    }
}
