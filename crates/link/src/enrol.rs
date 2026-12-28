//! The enrolment string: `scryer-tx1:<core fingerprint>:<token>@<core address>`.
//!
//! The core issues it; the worker takes it once. The address is
//! `host:port` (an IPv6 host in brackets).

pub const PREFIX: &str = "scryer-tx1";
/// Largest enrolment token accepted.
pub const MAX_TOKEN: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enrolment {
    pub address: String,
    /// BLAKE3 fingerprint of the core's ML-DSA-87 key, 64 hex digits.
    pub fingerprint: String,
    pub token: String,
}

impl Enrolment {
    pub fn encode(&self) -> String {
        format!("{PREFIX}:{}:{}@{}", self.fingerprint, self.token, self.address)
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.len() > 1024 {
            return None;
        }
        let (head, addr) = s.rsplit_once('@')?;
        let mut it = head.split(':');
        if it.next()? != PREFIX {
            return None;
        }
        let fp = it.next()?;
        let token = it.next()?;
        let hex = |x: &str| x.bytes().all(|b| b.is_ascii_hexdigit());
        if it.next().is_some()
            || fp.len() != 64
            || !hex(fp)
            || token.is_empty()
            || token.len() > MAX_TOKEN
            || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return None;
        }
        let (host, port) = addr.rsplit_once(':')?;
        if host.is_empty() || port.parse::<u16>().ok().filter(|p| *p != 0).is_none() || addr.bytes().any(|b| b.is_ascii_whitespace() || b == b'/' || b == b'@')
        {
            return None;
        }
        Some(Self { address: addr.into(), fingerprint: fp.to_ascii_lowercase(), token: token.into() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_refuses_malformed_strings() {
        let e = Enrolment { address: "[::1]:4500".into(), fingerprint: "ab".repeat(32), token: "00ff".into() };
        assert_eq!(Enrolment::parse(&e.encode()), Some(e));
        for bad in [
            "scryer-tx1:short:tok@h:1".to_string(),
            format!("other:{}:tok@h:1", "a".repeat(64)),
            format!("scryer-tx1:{}:tok@h", "a".repeat(64)),
            format!("scryer-tx1:{}:tok@h:0", "a".repeat(64)),
            format!("scryer-tx1:{}:@h:1", "a".repeat(64)),
            format!("scryer-tx1:{}:t:x@h:1", "a".repeat(64)),
            format!("scryer-tx1:{}:tok@h/x:1", "a".repeat(64)),
            format!("scryer-tx1:{}:tok@h:1", "g".repeat(64)),
        ] {
            assert_eq!(Enrolment::parse(&bad), None, "{bad}");
        }
    }
}
