//! The enrolment string: `scryer-tx1:<core fingerprint>:<token>@<core address>`.
//!
//! The core issues it; the worker takes it once. The address is a
//! [`CoreAddress`]: the core's web address
//! (`http[s]://host[:port][/base]`), at which the link is a WebSocket on the
//! port the web app is served on, or `host:port` of a TCP port of the link's
//! own. An IPv6 host is in brackets in both.
//!
//! A worker from before the web form takes such a string for malformed and
//! dials nothing; one with `host:port` means the same to every worker.

use std::fmt;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

pub const PREFIX: &str = "scryer-tx1";
/// Largest enrolment token accepted.
pub const MAX_TOKEN: usize = 256;
/// Largest enrolment string accepted, in bytes.
const MAX_ENROLMENT: usize = 1024;
/// Where the link is under the core's web address.
pub const LINK_PATH: &str = "transcode-link";

/// Which certificate a worker takes from the server at the core's `https` web
/// address. The operator's choice, for one worker and its core. On disk and on
/// the control channel it is whether any certificate is taken.
///
/// [`Self::Any`] does not weaken the link: the link's own handshake proves both
/// ends and encrypts inside the TLS, and pairing pins both keys by the code
/// people compare.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "bool", into = "bool")]
pub enum CoreCertificate {
    /// One this system trusts, for the address's own name.
    #[default]
    Trusted,
    /// Any, such as one signed by itself.
    Any,
}

impl CoreCertificate {
    pub fn is_trusted(&self) -> bool {
        match self {
            Self::Trusted => true,
            Self::Any => false,
        }
    }
}

impl From<bool> for CoreCertificate {
    fn from(any: bool) -> Self {
        if any { Self::Any } else { Self::Trusted }
    }
}

impl From<CoreCertificate> for bool {
    fn from(c: CoreCertificate) -> Self {
        !c.is_trusted()
    }
}

/// Where a worker reaches the core.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CoreAddress {
    /// A TCP port that takes nothing but links.
    Tcp(TcpAddress),
    /// The address the core's web app is reached at.
    Web(WebAddress),
}

/// The text is no address of either form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MalformedAddress;

impl fmt::Display for MalformedAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("neither http[s]://host[:port][/path] nor host:port")
    }
}

impl std::error::Error for MalformedAddress {}

impl FromStr for CoreAddress {
    type Err = MalformedAddress;

    fn from_str(s: &str) -> Result<Self, MalformedAddress> {
        // No `host:port` holds a slash, so the two never overlap.
        if s.contains("://") { s.parse().map(Self::Web) } else { s.parse().map(Self::Tcp) }
    }
}

impl fmt::Display for CoreAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp(a) => a.fmt(f),
            Self::Web(a) => a.fmt(f),
        }
    }
}

impl From<SocketAddr> for CoreAddress {
    fn from(a: SocketAddr) -> Self {
        Self::Tcp(a.into())
    }
}

impl From<TcpAddress> for CoreAddress {
    fn from(a: TcpAddress) -> Self {
        Self::Tcp(a)
    }
}

impl From<WebAddress> for CoreAddress {
    fn from(a: WebAddress) -> Self {
        Self::Web(a)
    }
}

/// `host:port`, an IPv6 host in brackets.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TcpAddress(String);

impl TcpAddress {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for TcpAddress {
    type Err = MalformedAddress;

    fn from_str(s: &str) -> Result<Self, MalformedAddress> {
        let (host, port) = s.rsplit_once(':').ok_or(MalformedAddress)?;
        if host.is_empty() || parse_port(port).is_none() || s.bytes().any(|b| b.is_ascii_whitespace() || b == b'/' || b == b'@') {
            return Err(MalformedAddress);
        }
        Ok(Self(s.into()))
    }
}

impl From<SocketAddr> for TcpAddress {
    fn from(a: SocketAddr) -> Self {
        Self(a.to_string())
    }
}

impl fmt::Display for TcpAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn parse_port(s: &str) -> Option<u16> {
    s.parse().ok().filter(|p| *p != 0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scheme {
    Http,
    /// TLS ends at whatever serves the address, usually a proxy before the
    /// core. The link does not rely on it: its own handshake proves both
    /// ends.
    Https,
}

impl Scheme {
    pub fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }

    fn websocket(self) -> &'static str {
        match self {
            Self::Http => "ws",
            Self::Https => "wss",
        }
    }
}

/// `http[s]://host[:port][/base]`: no credentials, query or fragment.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WebAddress {
    scheme: Scheme,
    /// Lower case, an IPv6 address in brackets.
    host: String,
    port: Option<u16>,
    /// Empty, or `/` and what follows without a slash at the end.
    base: String,
}

impl WebAddress {
    /// Longest host name accepted: the DNS limit.
    const MAX_HOST: usize = 253;
    /// Longest base path accepted.
    const MAX_BASE: usize = 256;

    pub fn scheme(&self) -> Scheme {
        self.scheme
    }

    /// The host as a resolver or a certificate names it: an IPv6 address
    /// without its brackets.
    pub fn host(&self) -> &str {
        self.host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(&self.host)
    }

    /// The port named, else the scheme's own.
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(self.scheme.default_port())
    }

    /// `host[:port]` as the address says it, for the `Host` header.
    pub fn authority(&self) -> String {
        match self.port {
            Some(port) => format!("{}:{port}", self.host),
            None => self.host.clone(),
        }
    }

    /// The path the link is at: [`LINK_PATH`] under the base path.
    pub fn link_path(&self) -> String {
        format!("{}/{LINK_PATH}", self.base)
    }

    /// The WebSocket URL a worker dials.
    pub fn link_url(&self) -> String {
        format!("{}://{}{}", self.scheme.websocket(), self.authority(), self.link_path())
    }
}

impl FromStr for WebAddress {
    type Err = MalformedAddress;

    fn from_str(s: &str) -> Result<Self, MalformedAddress> {
        let (scheme, rest) = s.split_once("://").ok_or(MalformedAddress)?;
        let scheme = [Scheme::Http, Scheme::Https].into_iter().find(|x| x.name().eq_ignore_ascii_case(scheme)).ok_or(MalformedAddress)?;
        let (authority, base) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        // A bracketed host holds colons of its own.
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !port.contains(']') => (host, Some(parse_port(port).ok_or(MalformedAddress)?)),
            _ => (authority, None),
        };
        Ok(Self { scheme, host: parse_host(host).ok_or(MalformedAddress)?, port, base: parse_base(base).ok_or(MalformedAddress)? })
    }
}

fn parse_host(host: &str) -> Option<String> {
    if let Some(inner) = host.strip_prefix('[') {
        let ip: Ipv6Addr = inner.strip_suffix(']')?.parse().ok()?;
        return Some(format!("[{ip}]"));
    }
    let named = !host.is_empty() && host.len() <= WebAddress::MAX_HOST && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
    named.then(|| host.to_ascii_lowercase())
}

/// The base path without its closing slashes: segments of characters a URL's
/// path holds as they are, `@` left out because an enrolment string ends its
/// token with one, and none that a server would resolve away.
fn parse_base(base: &str) -> Option<String> {
    let base = base.trim_end_matches('/');
    if base.is_empty() {
        return Some(String::new());
    }
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:%".contains(&b);
    let segment = |s: &str| !matches!(s, "" | "." | "..") && s.bytes().all(plain) && escapes_are_whole(s);
    (base.len() <= WebAddress::MAX_BASE && base.strip_prefix('/')?.split('/').all(segment)).then(|| base.to_string())
}

fn escapes_are_whole(s: &str) -> bool {
    s.split('%').skip(1).all(|after| after.as_bytes().get(..2).is_some_and(|two| two.iter().all(u8::is_ascii_hexdigit)))
}

impl From<SocketAddr> for WebAddress {
    /// The plain web server at `a`.
    fn from(a: SocketAddr) -> Self {
        let host = match a.ip() {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("[{ip}]"),
        };
        Self { scheme: Scheme::Http, host, port: Some(a.port()), base: String::new() }
    }
}

impl fmt::Display for WebAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}://{}{}", self.scheme.name(), self.authority(), self.base)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enrolment {
    pub address: CoreAddress,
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
        if s.len() > MAX_ENROLMENT {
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
        Some(Self { address: addr.parse().ok()?, fingerprint: fp.to_ascii_lowercase(), token: token.into() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enrolment(address: &str) -> Enrolment {
        Enrolment { address: address.parse().unwrap(), fingerprint: "ab".repeat(32), token: "00ff".into() }
    }

    #[test]
    fn round_trips_and_refuses_malformed_strings() {
        let e = enrolment("[::1]:4500");
        assert_eq!(e.encode(), format!("scryer-tx1:{}:00ff@[::1]:4500", "ab".repeat(32)));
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

    #[test]
    fn an_enrolment_names_a_web_address() {
        let e = enrolment("https://media.example/scryer/");
        assert_eq!(e.encode(), format!("scryer-tx1:{}:00ff@https://media.example/scryer", "ab".repeat(32)));
        assert_eq!(Enrolment::parse(&e.encode()), Some(e));
    }

    /// The rule every worker before the web form reads an address by: it
    /// takes no web address, so none is dialled as something else.
    #[test]
    fn no_web_address_passes_the_older_rule() {
        for web in ["http://h:1", "https://h:1/base", "http://[::1]:8080"] {
            assert!(web.parse::<WebAddress>().is_ok(), "{web}");
            assert!(web.parse::<TcpAddress>().is_err(), "{web}");
        }
    }

    #[test]
    fn a_web_address_says_what_to_dial() {
        for (text, shown, host, port, url) in [
            ("http://nas:8080", "http://nas:8080", "nas", 8080, "ws://nas:8080/transcode-link"),
            ("HTTPS://Media.Example", "https://media.example", "media.example", 443, "wss://media.example/transcode-link"),
            ("http://10.0.0.2/", "http://10.0.0.2", "10.0.0.2", 80, "ws://10.0.0.2/transcode-link"),
            ("https://[::1]:8443/a/b%20c/", "https://[::1]:8443/a/b%20c", "::1", 8443, "wss://[::1]:8443/a/b%20c/transcode-link"),
            ("http://[0:0::1]", "http://[::1]", "::1", 80, "ws://[::1]/transcode-link"),
        ] {
            let a: WebAddress = text.parse().unwrap();
            assert_eq!((a.to_string().as_str(), a.host(), a.port(), a.link_url().as_str()), (shown, host, port, url));
            assert_eq!(a.to_string().parse(), Ok(a));
        }
        let a: SocketAddr = "[::1]:80".parse().unwrap();
        assert_eq!(WebAddress::from(a).to_string(), "http://[::1]:80");
    }

    #[test]
    fn malformed_web_addresses_are_refused() {
        for bad in [
            "http://",
            "://h",
            "ftp://h",
            "ws://h",
            "http://h:0",
            "http://h:",
            "http://h:65536",
            "http://user@h",
            "http://user:pass@h",
            "http://h?x",
            "http://h/a?x",
            "http://h/a#x",
            "http://h/a b",
            "http://h/a\\b",
            "http://h//a",
            "http://h/../a",
            "http://h/./a",
            "http://h/a%2",
            "http://h/a%zz",
            "http://::1",
            "http://[::1",
            "http://[h]",
            "http://[::1]x:1",
            "http://h\u{e9}",
            "http://h/a\r\nX: y",
        ] {
            assert_eq!(bad.parse::<CoreAddress>(), Err(MalformedAddress), "{bad}");
        }
        assert!(format!("http://{}", "a".repeat(254)).parse::<WebAddress>().is_err());
        assert!(format!("http://h/{}", "a".repeat(256)).parse::<WebAddress>().is_err());
    }
}
