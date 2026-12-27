//! Aligned ranges of a Blu-ray's clips, decrypted straight from the disc
//! through MakeMKV's own library ([`library`]).
//!
//! The library does not read clip data: [`Decrypting`] reads the device and
//! the library only decrypts, so a drive that cannot read and a unit that
//! cannot be decrypted are different faults ([`RangeFault`]). What it
//! answers for a unit is not enough to trust it: it reports success for a
//! clip the disc does not have, for damaged input and after its own helper
//! process died. So a clip is looked up in the disc's listing first, every
//! packet of a decrypted unit must start where a transport packet does, and
//! units decrypted while the helper ended are dropped.
//!
//! Damage inside a packet's payload is not seen by any of this. Bytes from
//! here are as good as the drive's own error detection.
//!
//! With the copy-permission bits cleared ([`normalise`]), which the library
//! does for the first packet of a unit only, the bytes are those a backup
//! of the disc has.
//!
//! One user of the drive at a time: a caller holds the drive's place for as
//! long as this runs.
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Read, Seek};
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use mediaprobe::DiscReader;
use scryer_transcode_link::navigation_fault::IoFault;

use crate::unread::io_fault;

pub(crate) mod library;
#[cfg(any(target_os = "linux", all(windows, target_pointer_width = "64"), test))]
pub(crate) mod started;

/// What a Blu-ray encrypts at once: 32 source packets.
pub(crate) const UNIT: usize = 6144;
/// A source packet: a four-byte header and a transport packet.
const PACKET: usize = 192;
/// The byte every transport packet starts with.
const SYNC: u8 = 0x47;
/// How many units are read, decrypted and given out together.
const BATCH: u64 = 64;

/// Decrypts one unit of a clip in place.
pub(crate) trait Decryptor {
    /// `offset` is the unit's place in clip `clip`. False when it says it
    /// could not; true is no proof that it did.
    fn decrypt(&mut self, clip: u32, offset: u64, unit: &mut [u8; UNIT]) -> bool;

    /// Whether everything it decrypts with still runs.
    fn alive(&mut self) -> bool;
}

/// Why the library is not open on the disc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenFault {
    /// Not installed, or it lacks a function.
    LibraryMissing,
    /// It could not open the disc, and what it said of that when it said
    /// something this build knows.
    NotOpened(Option<OpenCause>),
}

/// The library's own reason for not opening a disc, by its message number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenCause {
    /// It finds no drive it can use.
    NoUsableDrive,
    /// It knows no device by the path given.
    UnknownDevice,
    /// The drive is there and its disc could not be opened.
    DiscNotOpened,
}

impl OpenCause {
    /// The cause a message of the library's names; most name none.
    pub(crate) fn of_message(number: u32) -> Option<Self> {
        match number {
            5042 => Some(Self::NoUsableDrive),
            2024 => Some(Self::UnknownDevice),
            5010 => Some(Self::DiscNotOpened),
            _ => None,
        }
    }
}

/// A read the drive failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DriveFault {
    /// Where in the clip.
    pub(crate) at: u64,
    /// The system's error; `None` for a clip that ended too early.
    pub(crate) io: Option<IoFault>,
}

/// Why a range was not given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RangeFault {
    /// The disc lists no such clip.
    NotOnDisc,
    /// The range is not of whole units inside the clip.
    NotWholeUnits,
    /// The drive could not read it, or would not.
    DiscUnreadable(DriveFault),
    /// The library is not open on the disc.
    Open(OpenFault),
    /// The library said it could not decrypt the unit at `at` in the clip.
    DecryptFailed { at: u64 },
    /// The library said it decrypted the unit at `at` in the clip, and what it
    /// gave is not a transport stream.
    SyncLost { at: u64 },
    /// The library's own helper process ended while it was at work.
    HelperEnded,
}

/// Clear the two copy-permission bits at the start of every packet, as a
/// backup of the disc has them.
fn normalise(unit: &mut [u8; UNIT]) {
    for packet in unit.as_chunks_mut::<PACKET>().0 {
        packet[0] &= 0x3f;
    }
}

/// The clip number a stream file is named by.
fn clip_number(path: &str) -> Option<u32> {
    path.rsplit('/').next()?.split_once('.')?.0.parse().ok()
}

/// The time that went into the ranges given so far.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Spent {
    /// Waiting for the drive.
    pub(crate) drive: Duration,
    /// In the library, opening the disc left out.
    pub(crate) library: Duration,
}

/// A disc whose clips are decrypted range by range. `open` opens the
/// library, once, for the first range asked for.
pub(crate) struct Decrypting<R, D, O> {
    disc: Rc<RefCell<DiscReader<R>>>,
    /// The disc's own stream files and their lengths.
    listed: HashMap<String, u64>,
    open: O,
    decryptor: Option<D>,
    spent: Spent,
}

impl<R: Read + Seek, D: Decryptor, O: FnMut() -> Result<D, OpenFault>> Decrypting<R, D, O> {
    pub(crate) fn new(disc: Rc<RefCell<DiscReader<R>>>, listed: HashMap<String, u64>, open: O) -> Self {
        Self { disc, listed, open, decryptor: None, spent: Spent::default() }
    }

    /// The length the disc lists for a clip.
    pub(crate) fn listed(&self, path: &str) -> Option<u64> {
        self.listed.get(path).copied()
    }

    pub(crate) fn spent(&self) -> Spent {
        self.spent
    }

    /// What was opened, for the caller to close.
    pub(crate) fn into_decryptor(self) -> Option<D> {
        self.decryptor
    }

    /// Give `take` the bytes of `range` of the clip at `path`, in order and
    /// a bounded piece at a time. The range must be of whole units. After a
    /// fault, what was given stands: each piece was checked before.
    pub(crate) fn range(&mut self, path: &str, range: Range<u64>, mut take: impl FnMut(&[u8])) -> Result<(), RangeFault> {
        let listed = self.listed(path).ok_or(RangeFault::NotOnDisc)?;
        let number = clip_number(path).ok_or(RangeFault::NotOnDisc)?;
        let unit = UNIT as u64;
        if range.is_empty() || range.end > listed || !range.start.is_multiple_of(unit) || !range.end.is_multiple_of(unit) {
            return Err(RangeFault::NotWholeUnits);
        }
        let mut piece = Vec::new();
        let mut at = range.start;
        while at < range.end {
            piece.resize((range.end - at).min(BATCH * unit) as usize, 0);
            let reading = Instant::now();
            let read = self.read(path, at, &mut piece);
            self.spent.drive += reading.elapsed();
            read?;
            if self.decryptor.is_none() {
                self.decryptor = Some((self.open)().map_err(RangeFault::Open)?);
            }
            let decryptor = self.decryptor.as_mut().ok_or(RangeFault::Open(OpenFault::NotOpened(None)))?;
            let decrypting = Instant::now();
            let mut decrypted = Ok(());
            for (n, unit) in piece.as_chunks_mut::<UNIT>().0.iter_mut().enumerate() {
                let at = at + (n * UNIT) as u64;
                if !decryptor.decrypt(number, at, unit) {
                    decrypted = Err(RangeFault::DecryptFailed { at });
                    break;
                }
                // A unit of zeros is none either.
                if !unit.as_chunks::<PACKET>().0.iter().all(|packet| packet[4] == SYNC) {
                    decrypted = Err(RangeFault::SyncLost { at });
                    break;
                }
                normalise(unit);
            }
            // Asked after the units it vouches for.
            let alive = decryptor.alive();
            self.spent.library += decrypting.elapsed();
            if !alive {
                return Err(RangeFault::HelperEnded);
            }
            decrypted?;
            take(&piece);
            at += piece.len() as u64;
        }
        Ok(())
    }

    /// The bytes at `at` of the file at `path` as the disc has them.
    pub(crate) fn read(&self, path: &str, at: u64, piece: &mut [u8]) -> Result<(), RangeFault> {
        // The disc's reader lists every name in upper case; the navigation
        // may have them as the mounted volume does.
        let path = path.to_ascii_uppercase();
        let mut filled = 0;
        while filled < piece.len() {
            let at = at.saturating_add(filled as u64);
            let failed = |io| Err(RangeFault::DiscUnreadable(DriveFault { at, io }));
            match self.disc.borrow_mut().read_at(&path, at, &mut piece[filled..]) {
                Ok(0) => return failed(None),
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(RangeFault::NotOnDisc),
                Err(e) => return failed(Some(io_fault(&e))),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iso_fixture::iso;
    use std::io::Cursor;

    const CLIP: &str = "BDMV/STREAM/00007.M2TS";
    const UNITS: u64 = 2 * BATCH + 3;

    /// Decrypts nothing: the disc's clip is in the clear, but for what each
    /// field breaks.
    #[derive(Clone, Copy, Default)]
    struct Stand {
        refuses: bool,
        zeroes: Option<u64>,
        ends_at: Option<u64>,
        ended: bool,
    }

    impl Decryptor for Stand {
        fn decrypt(&mut self, clip: u32, offset: u64, unit: &mut [u8; UNIT]) -> bool {
            assert_eq!(clip, 7);
            if self.zeroes == Some(offset) {
                unit.fill(0);
            }
            self.ended |= self.ends_at == Some(offset);
            // The library clears the bits of a unit's first packet only.
            unit[0] &= 0x3f;
            !self.refuses
        }

        fn alive(&mut self) -> bool {
            !self.ended
        }
    }

    /// Clear units with the copy-permission bits set on every packet.
    fn clip() -> Vec<u8> {
        let mut bytes = Vec::new();
        for n in 0..UNITS as usize * 32 {
            let mut packet = [n as u8; PACKET];
            packet[0] = 0xc0 | (n as u8 & 0x3f);
            packet[4] = SYNC;
            bytes.extend_from_slice(&packet);
        }
        bytes
    }

    /// As a backup has it.
    fn backup() -> Vec<u8> {
        let mut bytes = clip();
        bytes.iter_mut().step_by(PACKET).for_each(|b| *b &= 0x3f);
        bytes
    }

    fn ask(stand: Result<Stand, OpenFault>, listed: u64, path: &str, range: Range<u64>) -> (Result<(), RangeFault>, Vec<u8>) {
        let disc = DiscReader::open(Cursor::new(iso(&[("BDMV/STREAM/00007.m2ts", clip())])), 0).unwrap();
        let listed = HashMap::from([(CLIP.to_owned(), listed), ("BDMV/STREAM/00008.M2TS".to_owned(), listed)]);
        let mut decrypting = Decrypting::new(Rc::new(RefCell::new(disc)), listed, || stand);
        let mut got = Vec::new();
        let end = decrypting.range(path, range, |piece| got.extend_from_slice(piece));
        (end, got)
    }

    const WHOLE: u64 = UNITS * UNIT as u64;

    #[test]
    fn any_aligned_range_has_the_bytes_of_a_backup() {
        let unit = UNIT as u64;
        for range in [0..WHOLE, unit..2 * unit, (UNITS - 1) * unit..WHOLE, 3 * unit..(BATCH + 5) * unit] {
            let (end, got) = ask(Ok(Stand::default()), WHOLE, CLIP, range.clone());
            assert_eq!(end, Ok(()));
            assert!(got == backup()[range.start as usize..range.end as usize], "{range:?}");
        }
    }

    #[test]
    fn a_clip_not_listed_and_a_range_not_of_whole_units_are_never_asked_for() {
        let never = || Err(OpenFault::LibraryMissing);
        assert_eq!(ask(never(), WHOLE, "BDMV/STREAM/77777.M2TS", 0..WHOLE).0, Err(RangeFault::NotOnDisc));
        // Listed, and not in the disc's file system.
        assert_eq!(ask(never(), WHOLE, "BDMV/STREAM/00008.M2TS", 0..WHOLE).0, Err(RangeFault::NotOnDisc));
        let unit = UNIT as u64;
        for range in [0..0, 1..unit, 0..unit + 192, WHOLE..WHOLE + unit, unit..0, 0..u64::MAX - u64::MAX % unit] {
            assert_eq!(ask(never(), WHOLE, CLIP, range).0, Err(RangeFault::NotWholeUnits));
        }
    }

    #[test]
    fn a_read_the_drive_fails_and_a_unit_the_library_fails_are_told_apart() {
        let unit = UNIT as u64;
        // The listing says more than the disc gives.
        assert_eq!(
            ask(Ok(Stand::default()), 2 * WHOLE, CLIP, WHOLE..WHOLE + unit),
            (Err(RangeFault::DiscUnreadable(DriveFault { at: WHOLE, io: None })), vec![])
        );
        assert_eq!(ask(Ok(Stand { refuses: true, ..Stand::default() }), WHOLE, CLIP, 0..unit), (Err(RangeFault::DecryptFailed { at: 0 }), vec![]));
        // Success said of a unit of zeros, in the second piece.
        let (end, got) = ask(Ok(Stand { zeroes: Some((BATCH + 1) * unit), ..Stand::default() }), WHOLE, CLIP, 0..WHOLE);
        assert_eq!((end, got.len() as u64), (Err(RangeFault::SyncLost { at: (BATCH + 1) * unit }), BATCH * unit));
        let fault = OpenFault::NotOpened(Some(OpenCause::UnknownDevice));
        assert_eq!(ask(Err(fault), WHOLE, CLIP, 0..unit).0, Err(RangeFault::Open(fault)));
    }

    #[test]
    fn units_decrypted_as_the_helper_ended_are_dropped() {
        let unit = UNIT as u64;
        for at in [BATCH, 2 * BATCH - 1] {
            let (end, got) = ask(Ok(Stand { ends_at: Some(at * unit), ..Stand::default() }), WHOLE, CLIP, 0..WHOLE);
            assert_eq!((end, got.len() as u64), (Err(RangeFault::HelperEnded), BATCH * unit));
        }
    }

    #[test]
    fn a_message_number_names_its_cause_and_no_other_does() {
        assert_eq!(
            [5042, 2024, 5010, 5011, 1005].map(OpenCause::of_message),
            [Some(OpenCause::NoUsableDrive), Some(OpenCause::UnknownDevice), Some(OpenCause::DiscNotOpened), None, None,]
        );
    }
}
