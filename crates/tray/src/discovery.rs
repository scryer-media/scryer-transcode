//! Looks for Scryer on the local network, so its address need not be typed.
//!
//! The first word on the network can have the system ask the person for
//! permission, so nothing is sent and no socket is opened before they ask for
//! a look ([`Search::asked`], the only place one starts).
//!
//! One look lasts [`LOOK`] at most and ends sooner when it is dropped. It
//! runs on a thread of its own, beside the one of the mDNS library. Nothing
//! found is connected to or trusted: a result is a name to read and an
//! address for the field, both made from records anyone on the network can
//! send, and pairing has its code.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent};
use serde::Serialize;

use crate::pairing::Address;

/// What Scryer announces itself as.
const SERVICE: &str = "_scryer._tcp.local.";
const LOOK: Duration = Duration::from_secs(3);
const MAX_FOUND: usize = 16;
/// The longest name shown, in characters.
const MAX_NAME: usize = 64;
const MAX_PATH: usize = 256;
const MAX_HOST: usize = 253;
/// Where mDNS is spoken.
const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);

/// A Scryer that announced itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Found {
    pub name: String,
    /// For the address field.
    pub address: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Looking,
    /// Over, also where this computer has no multicast.
    Done,
}

struct Shared {
    state: State,
    found: Vec<Found>,
    cancelled: bool,
    daemon: Option<ServiceDaemon>,
}

/// The look the person asked for, while the window shows where a found
/// address goes.
pub struct Search {
    start: Box<dyn Fn() -> Look>,
    open: bool,
    look: Option<Look>,
}

impl Search {
    /// `changed` is called from a look's thread.
    pub fn new(changed: impl Fn() + Clone + Send + 'static) -> Self {
        Self::with(move || Look::start(look, changed.clone()))
    }

    fn with(start: impl Fn() -> Look + 'static) -> Self {
        Self { start: Box::new(start), open: false, look: None }
    }

    /// Whether the window shows where an address goes. That starts nothing;
    /// once it does not, a look is over. Says whether one ended.
    pub fn follow(&mut self, open: bool) -> bool {
        self.open = open;
        !open && self.look.take().is_some()
    }

    /// The person asked for a look. One that is under way goes on instead.
    pub fn asked(&mut self) {
        if self.open && self.look.as_ref().is_none_or(|look| look.state() == State::Done) {
            self.look = Some((self.start)());
        }
    }

    /// `None` until one was asked for.
    pub fn look(&self) -> Option<&Look> {
        self.look.as_ref()
    }
}

/// One look, until it is dropped.
pub struct Look {
    shared: Arc<Mutex<Shared>>,
}

impl Look {
    /// `run` is the look itself, on a thread of its own, which calls `changed`.
    fn start<C: Fn() + Send + 'static>(run: impl FnOnce(&Mutex<Shared>, &C) + Send + 'static, changed: C) -> Self {
        let shared = Arc::new(Mutex::new(Shared { state: State::Looking, found: Vec::new(), cancelled: false, daemon: None }));
        let of = shared.clone();
        let thread = std::thread::Builder::new().name("discovery".into()).spawn(move || {
            run(&of, &changed);
            lock(&of).state = State::Done;
            changed();
        });
        if thread.is_err() {
            lock(&shared).state = State::Done;
        }
        Self { shared }
    }

    pub fn state(&self) -> State {
        lock(&self.shared).state
    }

    pub fn found(&self) -> Vec<Found> {
        lock(&self.shared).found.clone()
    }
}

impl Drop for Look {
    fn drop(&mut self) {
        let mut shared = lock(&self.shared);
        shared.cancelled = true;
        // Its end closes the channel the look waits on.
        if let Some(daemon) = shared.daemon.take() {
            let _ = daemon.shutdown();
        }
    }
}

fn lock(shared: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

fn look(shared: &Mutex<Shared>, changed: &impl Fn()) {
    // The library does not say when it has no network to speak on.
    let multicast = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).and_then(|socket| socket.join_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED));
    if multicast.is_err() {
        return;
    }
    let Ok(daemon) = ServiceDaemon::new() else { return };
    let events = daemon.browse(SERVICE);
    {
        let mut shared = lock(shared);
        if shared.cancelled {
            let _ = daemon.shutdown();
            return;
        }
        shared.daemon = Some(daemon);
    }
    let until = Instant::now() + LOOK;
    if let Ok(events) = &events {
        while let Ok(event) = events.recv_deadline(until) {
            let ServiceEvent::ServiceResolved(service) = event else { continue };
            let Some(found) = Record::of(&service).and_then(|record| record.read()) else { continue };
            let mut shared = lock(shared);
            if add(&mut shared.found, found) {
                drop(shared);
                changed();
            }
        }
    }
    if let Some(daemon) = lock(shared).daemon.take() {
        let _ = daemon.shutdown();
    }
}

/// Whether it was new, and there was room.
fn add(all: &mut Vec<Found>, found: Found) -> bool {
    // One Scryer is told once for each network it is on.
    if all.len() >= MAX_FOUND || all.iter().any(|f| f.address == found.address) {
        return false;
    }
    all.push(found);
    true
}

/// What one announcement says, as it came.
#[derive(Clone)]
struct Record<'a> {
    name: &'a str,
    host: &'a str,
    port: u16,
    addresses: Vec<IpAddr>,
    version: Option<&'a str>,
    path: Option<&'a str>,
    tls: Option<&'a str>,
    pair: Option<&'a str>,
}

impl<'a> Record<'a> {
    fn of(service: &'a ResolvedService) -> Option<Self> {
        let property = |key| service.get_property_val_str(key);
        Some(Self {
            name: service.fullname.strip_suffix(SERVICE)?.strip_suffix('.')?,
            host: &service.host,
            port: service.port,
            addresses: service.addresses.iter().map(|a| a.to_ip_addr()).collect(),
            version: property("v"),
            path: property("path"),
            tls: property("tls"),
            pair: property("pair"),
        })
    }

    /// `None` for one that is not whole, does not pair, or holds anything an
    /// address may not.
    fn read(&self) -> Option<Found> {
        if self.version != Some("1") || self.pair != Some("1") || self.port == 0 {
            return None;
        }
        let scheme = match self.tls {
            Some("1") => "https",
            Some("0") => "http",
            Some(_) | None => return None,
        };
        let path = self.path.unwrap_or("/");
        if !path.starts_with('/') || path.len() > MAX_PATH {
            return None;
        }
        let host = self.host()?;
        let address = Address::parse(&format!("{scheme}://{host}:{}{path}", self.port))?.shown()?;
        let name = readable(self.name);
        Some(Found { name: if name.is_empty() { host } else { name }, address })
    }

    /// Its name on this network, or its address where that is none. A name
    /// of the wider world is not taken from an announcement.
    fn host(&self) -> Option<String> {
        let host = self.host.trim_end_matches('.');
        let label = |l: &str| !l.is_empty() && l.len() <= 63 && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if host.len() <= MAX_HOST && host.to_ascii_lowercase().ends_with(".local") && host.split('.').all(label) {
            return Some(host.to_ascii_lowercase());
        }
        let mut usable: Vec<IpAddr> = self.addresses.iter().copied().filter(usable).collect();
        // IPv4 first, and the same one each time.
        usable.sort_unstable();
        usable.first().map(|address| match address {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        })
    }
}

fn usable(address: &IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => !(v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast()),
        // A link-local one needs its network named, which a URL cannot.
        IpAddr::V6(v6) => !(v6.is_loopback() || v6.is_unicast_link_local() || v6.is_unspecified() || v6.is_multicast()),
    }
}

/// The name without the backslashes some announce a dot with, and without what
/// is not seen or turns the text around it.
fn readable(name: &str) -> String {
    let unseen = |c: char| {
        c.is_control() || matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    };
    let name = name.replace("\\.", ".").replace("\\\\", "\\");
    let kept: String = name.chars().filter(|c| !unseen(*c)).take(MAX_NAME).collect();
    kept.trim().to_string()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{Sender, channel};

    use super::*;

    /// A search whose looks touch no network: how many were started, and what
    /// ends the one under way.
    fn search() -> (Search, Arc<AtomicUsize>, Sender<()>) {
        let started = Arc::new(AtomicUsize::new(0));
        let (end, ended) = channel::<()>();
        let ended = Arc::new(Mutex::new(ended));
        let count = started.clone();
        let search = Search::with(move || {
            count.fetch_add(1, Ordering::SeqCst);
            let ended = ended.clone();
            let run = move |_: &Mutex<Shared>, _: &fn()| {
                let _ = ended.lock().unwrap().recv();
            };
            Look::start(run, (|| {}) as fn())
        });
        (search, started, end)
    }

    #[test]
    fn only_the_click_starts_a_look_and_only_one() {
        let (mut search, started, _end) = search();
        // The window opens, is drawn again and again, closes and opens.
        for open in [true, true, false, true] {
            assert!(!search.follow(open));
        }
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert!(search.look().is_none());
        search.asked();
        search.asked();
        assert!(!search.follow(true));
        assert_eq!(started.load(Ordering::SeqCst), 1);
        assert_eq!(search.look().map(Look::state), Some(State::Looking));
    }

    #[test]
    fn closing_the_window_ends_the_look_and_opening_it_starts_none() {
        let (mut search, started, _end) = search();
        search.follow(true);
        search.asked();
        let shared = search.look().unwrap().shared.clone();
        assert!(search.follow(false));
        assert!(lock(&shared).cancelled);
        // A click that was on its way when the window closed.
        search.asked();
        assert!(!search.follow(true));
        assert!(search.look().is_none());
        assert_eq!(started.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_look_that_is_over_can_be_asked_for_again() {
        let started = Arc::new(AtomicUsize::new(0));
        let count = started.clone();
        let (over, done) = channel();
        let mut search = Search::with(move || {
            count.fetch_add(1, Ordering::SeqCst);
            let over = over.clone();
            Look::start(|_, _| {}, move || over.send(()).unwrap())
        });
        search.follow(true);
        for times in 1..=2 {
            search.asked();
            done.recv_timeout(Duration::from_secs(60)).unwrap();
            assert_eq!(search.look().map(Look::state), Some(State::Done));
            assert_eq!(started.load(Ordering::SeqCst), times);
        }
    }

    fn record() -> Record<'static> {
        Record {
            name: "Living Room",
            host: "Media-Box.local.",
            port: 8080,
            addresses: vec!["192.0.2.9".parse().unwrap()],
            version: Some("1"),
            path: Some("/"),
            tls: Some("0"),
            pair: Some("1"),
        }
    }

    fn address(record: Record<'_>) -> Option<String> {
        record.read().map(|f| f.address)
    }

    #[test]
    fn a_record_becomes_an_address() {
        assert_eq!(record().read(), Some(Found { name: "Living Room".into(), address: "http://media-box.local:8080".into() }));
        let secure = Record { tls: Some("1"), port: 443, path: Some("/scryer/"), ..record() };
        assert_eq!(address(secure).as_deref(), Some("https://media-box.local/scryer"));
        assert_eq!(address(Record { path: None, ..record() }).as_deref(), Some("http://media-box.local:8080"));
    }

    #[test]
    fn without_a_name_on_this_network_its_address_is_taken() {
        let at =
            |addresses: &[&str]| address(Record { host: "box.example.com.", addresses: addresses.iter().map(|a| a.parse().unwrap()).collect(), ..record() });
        assert_eq!(at(&["2001:db8::7", "127.0.0.1", "169.254.1.1", "192.0.2.9"]).as_deref(), Some("http://192.0.2.9:8080"));
        assert_eq!(at(&["fe80::1", "2001:db8::7"]).as_deref(), Some("http://[2001:db8::7]:8080"));
        assert_eq!(at(&["::1", "fe80::1"]), None);
        assert_eq!(at(&[]), None);
    }

    #[test]
    fn what_is_not_whole_or_not_for_this_app_is_passed_over() {
        let long = format!("/{}", "a".repeat(MAX_PATH));
        for strange in [
            Record { version: Some("2"), ..record() },
            Record { version: None, ..record() },
            Record { pair: Some("0"), ..record() },
            Record { pair: None, ..record() },
            Record { tls: None, ..record() },
            Record { tls: Some("yes"), ..record() },
            Record { port: 0, ..record() },
            Record { path: Some("scryer"), ..record() },
            Record { path: Some("/?next=1"), ..record() },
            Record { path: Some("/#x"), ..record() },
            Record { path: Some("/a b"), ..record() },
            Record { path: Some("/@other.example"), ..record() },
            Record { path: Some(&long), ..record() },
        ] {
            assert_eq!(address(strange), None);
        }
        // A host that would change the address around it is not one.
        for host in ["user@media.local.", "a/b.local.", "..local.", "media:9.local."] {
            assert_eq!(address(Record { host, addresses: Vec::new(), ..record() }), None, "{host}");
        }
    }

    #[test]
    fn a_hostile_name_is_short_plain_text() {
        let name = |name: &str| Record { name, ..record() }.read().unwrap().name;
        // The page puts it in as text; it is not changed for that.
        assert_eq!(name("<b onclick=x>Scryer</b>"), "<b onclick=x>Scryer</b>");
        assert_eq!(name("Scr\u{202e}yer\n\u{0}\u{200b}"), "Scryer");
        assert_eq!(name(&"é".repeat(500)).chars().count(), MAX_NAME);
        assert_eq!(name(r"St\. Example\\2"), r"St. Example\2");
        assert_eq!(name(" \u{202e}\t"), "media-box.local");
    }

    #[test]
    fn only_so_many_are_kept_and_each_once() {
        let mut all = Vec::new();
        let found = |n: usize| Found { name: "one".into(), address: format!("http://box{n}.local") };
        assert!(add(&mut all, found(0)));
        assert!(!add(&mut all, found(0)));
        for n in 1..100 {
            add(&mut all, found(n));
        }
        assert_eq!(all.len(), MAX_FOUND);
    }
}
