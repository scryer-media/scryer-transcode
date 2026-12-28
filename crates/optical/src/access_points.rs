//! Where a Blu-ray clip can be decoded from: the entry point map of its clip
//! information file (`BDMV/CLIPINF/nnnnn.clpi`). It names the packets a
//! picture that needs no other starts in, one every second or so, and when
//! each is shown.
//!
//! The file is the disc's and is not trusted: every place in it is checked,
//! the map holds at most [`MAX_POINTS`], and one that does not hold together
//! is no map.

/// The most entry points of one map: 36 hours of one every second.
pub const MAX_POINTS: usize = 128 << 10;

/// A packet a picture that needs no other starts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessPoint {
    /// When it is shown, on the clip's 45 kHz clock, within 1/175 of a second.
    pub time_45k: u32,
    /// The packet's number in the clip, of 192 bytes each.
    pub packet: u32,
}

fn word(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(*data.get(at..)?.first_chunk()?))
}

fn half(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(*data.get(at..)?.first_chunk()?))
}

/// The entry points of the clip's main video, in the order they lie in it:
/// those of the lowest packet id mapped, which a Blu-ray gives its main
/// video. `information` is the clip's information file and `packets` how many
/// the clip has. `None` when it has no map, or one that does not hold
/// together.
pub fn access_points(information: &[u8], packets: u64) -> Option<Vec<AccessPoint>> {
    if information.get(..4)? != b"HDMV" {
        return None;
    }
    let at = usize::try_from(word(information, 16)?).ok()?;
    let length = usize::try_from(word(information, at)?).ok()?;
    let from = at.checked_add(4)?;
    let map = information.get(from..from.checked_add(length)?)?;
    // An entry point map, and no other kind.
    if map.get(1)? & 15 != 1 {
        return None;
    }
    // Every offset of the map counts from its third byte.
    let map = map.get(2..)?;
    let streams = usize::from(*map.get(1)?);
    let stream = |n: usize| {
        let entry = map.get(2 + n * 12..)?.first_chunk::<12>()?;
        Some((half(entry, 0)?, entry))
    };
    let (_, entry) = (0..streams).map(stream).collect::<Option<Vec<_>>>()?.into_iter().min_by_key(|(pid, _)| *pid)?;
    // Ten bits reserved, four of kind, then how many of each.
    let counts = u64::from(half(entry, 2)?) << 32 | u64::from(word(entry, 4)?);
    let (coarse_count, fine_count) = (((counts >> 18) & 0xffff) as usize, (counts & 0x3_ffff) as usize);
    if coarse_count == 0 || fine_count == 0 || fine_count > MAX_POINTS {
        return None;
    }
    let table = map.get(usize::try_from(word(entry, 8)?).ok()?..)?;
    let coarse = table.get(4..)?.get(..coarse_count * 8)?;
    let fine = table.get(usize::try_from(word(table, 0)?).ok()?..)?.get(..fine_count * 4)?;
    let coarse: Vec<(usize, u32, u32)> = coarse
        .as_chunks::<8>()
        .0
        .iter()
        .map(|entry| Some(((word(entry, 0)? >> 14) as usize, (word(entry, 0)? & 0x3ffe) << 18, word(entry, 4)? & !0x1_ffff)))
        .collect::<Option<_>>()?;
    if coarse.first()?.0 != 0 {
        return None;
    }
    let mut points: Vec<AccessPoint> = Vec::new();
    for (n, (first, time, packet)) in coarse.iter().enumerate() {
        let next = coarse.get(n + 1).map_or(fine_count, |(first, ..)| *first);
        if *first >= next {
            return None;
        }
        for entry in fine.as_chunks::<4>().0.get(*first..next)? {
            let entry = u32::from_be_bytes(*entry);
            let point = AccessPoint { time_45k: time | ((entry >> 17) & 0x7ff) << 8, packet: packet | entry & 0x1_ffff };
            if u64::from(point.packet) >= packets || points.last().is_some_and(|last| last.packet >= point.packet) {
                return None;
            }
            points.push(point);
        }
    }
    Some(points)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::menu_fixture::clip_information;

    #[test]
    fn a_map_gives_its_points_in_order() {
        // Across more than one step of both counts, and past 2^17 packets.
        let points = [(45_056, 0), (90_112, 320), (900_096, 131_000), (6_000_128, 200_000)];
        let read = access_points(&clip_information(&points), 200_001).unwrap();
        assert_eq!(read.iter().map(|p| (p.time_45k, p.packet)).collect::<Vec<_>>(), points);
    }

    #[test]
    fn a_map_that_does_not_hold_together_is_none() {
        let points = [(45_056, 0), (90_112, 320)];
        let good = clip_information(&points);
        assert!(access_points(&good, 321).is_some());
        assert_eq!(access_points(&good, 320), None, "past the clip's end");
        assert_eq!(access_points(&clip_information(&[(45_056, 320), (90_112, 320)]), 400), None, "packets that do not rise");
        for cut in 0..good.len() {
            assert_eq!(access_points(&good[..cut], 321), None, "cut at {cut}");
        }
        assert_eq!(access_points(&[0xff; 4096], 1 << 32), None);
    }
}
