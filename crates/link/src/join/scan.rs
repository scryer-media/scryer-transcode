//! Where a video segment and a killed run's side piece end, read from
//! their last clusters.
//!
//! A run that is stopped keeps the video segments it closed and the side
//! piece it streamed so far, cut wherever the stop found it. The next run
//! starts where they end. Both are read from the back: the clusters are
//! walked by their sizes alone, and only the last few are parsed, so the
//! cost is a few reads per cluster plus the tail, not the whole piece.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufReader, Read, Seek, SeekFrom};

use crate::join::ebml::{self, UNKNOWN_SIZE, id};
use crate::join::error::{InputRef, JoinError};
use crate::join::job::{Boundary, JoinLimits};
use crate::join::reader::{Block, MkvReader, ReaderState};

/// Where one track of a killed run's side piece ends, and so where the next
/// run's piece of it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackEnd {
    pub track: u64,
    /// The piece keeps the track's blocks before this one; the next run
    /// starts at it. `None`: the piece keeps nothing of the track, and the
    /// next run starts where this one did.
    pub end: Option<Boundary>,
}

/// What a killed run's side piece holds of each track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PieceEnds {
    pub timestamp_scale: u64,
    /// One entry per track of the piece, in its header's order.
    pub tracks: Vec<TrackEnd>,
    /// The latest block timestamp in the piece's last whole cluster.
    pub last_ts: Option<i64>,
    /// The earliest block timestamp in the piece's first cluster.
    pub first_ts: Option<i64>,
}

/// The first and last frame time of a finished video segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentSpan {
    pub timestamp_scale: u64,
    /// The timestamp of the segment's first block (its first key frame).
    pub first_ts: i64,
    /// The latest timestamp of any of its frames.
    pub last_ts: i64,
}

/// Frames read from the end of a segment for its last frame time: more
/// than any encoder's reorder delay, so the frame shown last is among them.
const SEGMENT_TAIL_BLOCKS: usize = 64;

/// What one cluster holds of each track, kept per track and not per block:
/// a cluster may hold any number of blocks.
#[derive(Debug, Default)]
struct ClusterTracks {
    /// The latest timestamp of any block.
    latest: Option<i64>,
    tracks: HashMap<u64, TrackInCluster>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrackInCluster {
    /// The latest timestamp of its blocks.
    latest: i64,
    /// The timestamp of its last key block, in file order.
    last_key: Option<i64>,
}

impl ClusterTracks {
    fn add(&mut self, track: u64, ts: i64, key: bool) {
        self.latest = Some(self.latest.map_or(ts, |l| l.max(ts)));
        let seen = self.tracks.entry(track).or_insert(TrackInCluster { latest: ts, last_key: None });
        seen.latest = seen.latest.max(ts);
        if key {
            seen.last_key = Some(ts);
        }
    }
}

/// Where each track of a killed run's side piece ends.
///
/// `starts` names, per track, where the run's piece of it began (see
/// [`crate::join::TrackContinuation::start`]). A track ends at its last key block
/// in the piece's whole clusters: the blocks before it are kept, and the
/// next run starts at it. A track with no block in the last `idle_ns` of
/// the piece (a subtitle between lines) ends at the first block from that
/// window's start on: everything earlier was written, since a muxer holds
/// a track's packets back by far less than the window. A track the piece
/// never reached past its start keeps nothing.
///
/// A piece whose header is cut, or whose clusters have no size, is refused.
pub fn side_piece_ends<R: Read + Seek>(r: R, starts: &[(u64, Option<Boundary>)], idle_ns: u64, limits: &JoinLimits) -> Result<PieceEnds, JoinError> {
    let input = InputRef::SidePiece(0);
    let mut buf = BufReader::new(r);
    let walk = Walk::read(&mut buf, input, limits)?;
    let scale = walk.base.timestamp_scale;
    let idle = i64::try_from(idle_ns / scale.max(1)).unwrap_or(i64::MAX);
    let numbers: Vec<u64> = walk.tracks.clone();
    let mut last_key: HashMap<u64, i64> = HashMap::new();
    // Tracks with a block in the window and no key block after it yet.
    let mut busy: HashSet<u64> = HashSet::new();
    // Tracks with a block in the window.
    let mut active: HashSet<u64> = HashSet::new();
    let mut idle_from: Option<i64> = None;
    let mut last_ts: Option<i64> = None;
    let mut idle_settled = false;
    for &(payload, end) in walk.clusters.iter().rev() {
        let mut held = ClusterTracks::default();
        walk.blocks(&mut buf, payload, end, input, limits, |b| held.add(b.track, b.ts, b.key))?;
        let max_ts = held.latest;
        if last_ts.is_none() {
            last_ts = max_ts;
            idle_from = max_ts.map(|x| x.saturating_sub(idle));
        }
        if let Some(f) = idle_from {
            active.extend(held.tracks.iter().filter(|(_, seen)| seen.latest >= f).map(|(track, _)| *track));
        }
        for t in &numbers {
            if last_key.contains_key(t) {
                continue;
            }
            let Some(seen) = held.tracks.get(t) else {
                continue;
            };
            if let Some(k) = seen.last_key {
                last_key.insert(*t, k);
                busy.remove(t);
            } else if active.contains(t) {
                busy.insert(*t);
            }
        }
        // Once the window is behind, a track that showed no block in it is
        // idle, and only tracks still looking for a key need more clusters.
        if let (Some(f), Some(m)) = (idle_from, max_ts)
            && m < f
        {
            idle_settled = true;
        }
        let unresolved = numbers.iter().filter(|t| !last_key.contains_key(t));
        let looking = if idle_settled { unresolved.filter(|t| busy.contains(t)).count() } else { unresolved.count() };
        if looking == 0 {
            break;
        }
    }
    let starts: HashMap<u64, Option<Boundary>> = starts.iter().copied().collect();
    let tracks = numbers
        .iter()
        .map(|&track| {
            let start = starts.get(&track).copied().flatten();
            // A track idle through the window ends at the window's start, so
            // the next run need not read back to its last block.
            let end = match last_key.get(&track) {
                Some(&k) if active.contains(&track) => Some(Boundary::KeyAt(k)),
                None if busy.contains(&track) => None,
                _ => idle_from.map(Boundary::From),
            };
            TrackEnd { track, end: end.filter(|e| reaches(start, *e)) }
        })
        .collect();
    Ok(PieceEnds { timestamp_scale: scale, tracks, last_ts, first_ts: walk.first_ts(&mut buf, input, limits)? })
}

/// Whether a track that starts at `start` reaches `end` in the same piece,
/// so the piece keeps the blocks between them.
fn reaches(start: Option<Boundary>, end: Boundary) -> bool {
    let at = |b: Boundary| match b {
        Boundary::KeyAt(t) | Boundary::From(t) => t,
    };
    match (start, end) {
        (None, _) => true,
        (Some(s), Boundary::KeyAt(k)) => k >= at(s),
        (Some(s), Boundary::From(f)) => f > at(s),
    }
}

/// The first and last frame time of a finished video segment.
pub fn segment_span<R: Read + Seek>(r: R, limits: &JoinLimits) -> Result<SegmentSpan, JoinError> {
    let input = InputRef::Segment(0);
    let mut buf = BufReader::new(r);
    let walk = Walk::read(&mut buf, input, limits)?;
    let first_ts = walk.first_ts(&mut buf, input, limits)?;
    let mut last: Option<i64> = None;
    let mut count = 0usize;
    for &(payload, end) in walk.clusters.iter().rev() {
        walk.blocks(&mut buf, payload, end, input, limits, |b| {
            count += 1;
            last = Some(last.map_or(b.ts, |m: i64| m.max(b.ts)));
        })?;
        if count >= SEGMENT_TAIL_BLOCKS {
            break;
        }
    }
    match (first_ts, last) {
        (Some(first_ts), Some(last_ts)) => Ok(SegmentSpan { timestamp_scale: walk.base.timestamp_scale, first_ts, last_ts }),
        _ => Err(JoinError::SegmentEmpty { segment: 0 }),
    }
}

/// An input's header and the clusters it holds whole, found by their sizes.
struct Walk {
    base: ReaderState,
    tracks: Vec<u64>,
    /// (payload offset, end offset) of each whole cluster, in file order.
    clusters: Vec<(u64, u64)>,
}

impl Walk {
    fn read<R: Read + Seek>(buf: &mut BufReader<R>, input: InputRef, limits: &JoinLimits) -> Result<Self, JoinError> {
        let io_err = |e: io::Error| JoinError::InputUnreadable { input, kind: e.kind() };
        let len = buf.seek(SeekFrom::End(0)).map_err(io_err)?;
        buf.seek(SeekFrom::Start(0)).map_err(io_err)?;
        let reader = MkvReader::open(&mut *buf, limits).map_err(|e| e.with(input))?;
        let tracks = reader.header.tracks.iter().map(|t| t.number).collect();
        let base = reader.state();
        drop(reader);
        let mut clusters = Vec::new();
        if !base.in_cluster {
            return Ok(Self { base, tracks, clusters });
        }
        let Some(mut end) = base.cluster_end else {
            return Err(JoinError::Malformed { input, at: base.pos, what: crate::join::error::Malformation::UnknownSize });
        };
        let mut payload = base.pos;
        loop {
            if end > len {
                break;
            }
            if clusters.len() >= limits.max_cue_points {
                return Err(JoinError::JobOutOfBounds);
            }
            clusters.push((payload, end));
            // The next level-1 element, by its header alone.
            let mut pos = end;
            let next = loop {
                if base.seg_end.is_some_and(|e| pos >= e) || pos >= len {
                    break None;
                }
                let Some((eid, size, hlen)) = element_header(buf, pos, len).map_err(io_err)? else {
                    break None;
                };
                if size == UNKNOWN_SIZE {
                    break None;
                }
                let body = pos + hlen;
                if eid == id::CLUSTER {
                    break Some((body, body.saturating_add(size)));
                }
                if !ebml::is_level1(eid) && eid != id::VOID && eid != id::CRC32 {
                    break None;
                }
                pos = body.saturating_add(size);
            };
            let Some((p, e)) = next else { break };
            payload = p;
            end = e;
        }
        Ok(Self { base, tracks, clusters })
    }

    /// Every block of one cluster, in file order.
    fn blocks<R: Read + Seek>(
        &self,
        buf: &mut BufReader<R>,
        payload: u64,
        end: u64,
        input: InputRef,
        limits: &JoinLimits,
        mut f: impl FnMut(Block),
    ) -> Result<(), JoinError> {
        buf.seek(SeekFrom::Start(payload)).map_err(|e| JoinError::InputUnreadable { input, kind: e.kind() })?;
        let state = ReaderState { pos: payload, in_cluster: true, cluster_end: Some(end), cluster_ts: None, ..self.base.clone() };
        let mut reader = MkvReader::resume(&mut *buf, limits, &state);
        while reader.state().pos < end {
            match reader.next_block().map_err(|e| e.with(input))? {
                Some(b) => f(b),
                None => break,
            }
        }
        Ok(())
    }

    /// The first block timestamp of the first cluster.
    fn first_ts<R: Read + Seek>(&self, buf: &mut BufReader<R>, input: InputRef, limits: &JoinLimits) -> Result<Option<i64>, JoinError> {
        let Some(&(payload, end)) = self.clusters.first() else {
            return Ok(None);
        };
        let mut first = None;
        self.blocks(buf, payload, end, input, limits, |b| {
            first = Some(first.map_or(b.ts, |m: i64| m.min(b.ts)));
        })?;
        Ok(first)
    }
}

/// The element header at `pos`: (id, size, header length), or `None` when
/// it does not fit before `len`.
fn element_header<R: Read + Seek>(buf: &mut BufReader<R>, pos: u64, len: u64) -> io::Result<Option<(u32, u64, u64)>> {
    buf.seek(SeekFrom::Start(pos))?;
    let room = usize::try_from((len - pos).min(12)).unwrap_or(12);
    let mut head = [0u8; 12];
    buf.read_exact(&mut head[..room])?;
    let head = &head[..room];
    let Some((eid, il)) = ebml::parse_id(head) else {
        return Ok(None);
    };
    let Some((size, sl)) = ebml::parse_size(&head[il..]) else {
        return Ok(None);
    };
    Ok(Some((eid, size, (il + sl) as u64)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::join::synth::{SynthFile, SynthPacket, SynthTrack};

    #[test]
    fn a_cluster_of_many_blocks_is_held_as_one_entry_a_track() {
        let mut held = ClusterTracks::default();
        for i in 0..200_000i64 {
            held.add(1 + (i % 2) as u64, i, i % 1000 == 0);
        }
        // A frame shown before the key block stored ahead of it.
        held.add(2, 5, true);
        assert_eq!(held.latest, Some(199_999));
        assert_eq!(
            held.tracks,
            HashMap::from([(1, TrackInCluster { latest: 199_998, last_key: Some(199_000) }), (2, TrackInCluster { latest: 199_999, last_key: Some(5) })])
        );
    }

    #[test]
    fn a_piece_of_many_tiny_blocks_ends_where_its_last_key_blocks_are() {
        let file = SynthFile { tracks: vec![SynthTrack::video(1, 11), SynthTrack::opus(2, 12)], ..SynthFile::default() };
        let packets: Vec<SynthPacket> =
            (0..4000i64).flat_map(|i| [SynthPacket::simple(1, i, i % 1500 == 0, vec![0]), SynthPacket::simple(2, i, true, vec![0])]).collect();
        let bytes = file.to_bytes(&packets);
        let ends = side_piece_ends(io::Cursor::new(bytes), &[], 1_000_000_000, &JoinLimits::default()).unwrap();
        assert_eq!(ends.tracks, vec![TrackEnd { track: 1, end: Some(Boundary::KeyAt(3000)) }, TrackEnd { track: 2, end: Some(Boundary::KeyAt(3999)) }]);
    }
}
