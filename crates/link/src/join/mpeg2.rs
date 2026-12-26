//! What an MPEG-2 track's CodecPrivate, its sequence headers, says of the
//! pictures.

/// The start code of a sequence header.
const SEQUENCE_HEADER: &[u8] = &[0, 0, 1, 0xB3];
/// The start code of an extension.
const EXTENSION: &[u8] = &[0, 0, 1, 0xB5];
/// A sequence extension's identifier, the first four bits after its start
/// code.
const SEQUENCE_EXTENSION: u8 = 1;

/// The code that ends a sequence.
const SEQUENCE_END: &[u8] = &[0, 0, 1, 0xB7];

/// The Matroska CodecID of MPEG-2 video.
pub(crate) const CODEC: &[u8] = b"V_MPEG2";

fn after<'a>(b: &'a [u8], code: &[u8]) -> Option<&'a [u8]> {
    let at = b.windows(code.len()).position(|w| w == code)?;
    b.get(at + code.len()..)
}

/// What every piece of one title must share: the picture's size, its aspect
/// ratio, its frame rate and its chroma format. The rest, the bit rate, the
/// buffer size, the quantiser matrices and whether every picture is
/// progressive, may differ from piece to piece, since a decoder takes it
/// from the sequence header each piece starts with. `None` when `private`
/// is not a sequence header with its extension.
pub(crate) fn shape(private: &[u8]) -> Option<[u8; 7]> {
    let header = after(private, SEQUENCE_HEADER)?;
    let extension = after(header, EXTENSION)?;
    let (&[a, b, c, d], &[id, chroma, size, _, _, rate]) = (header.first_chunk::<4>()?, extension.first_chunk::<6>()?);
    if id >> 4 != SEQUENCE_EXTENSION {
        return None;
    }
    Some([a, b, c, d, chroma & 0x07, size & 0xE0, rate & 0x7F])
}

/// Whether a coded picture starts with its own sequence header.
pub(crate) fn starts_sequence(picture: &[u8]) -> bool {
    picture.starts_with(SEQUENCE_HEADER)
}

/// Whether a coded picture closes its sequence: no picture follows it at
/// the frame rate, and the last one shown stays up, as a disc's stills do.
pub(crate) fn ends_sequence(picture: &[u8]) -> bool {
    let len = picture.iter().rposition(|b| *b != 0).map_or(0, |last| last + 1);
    picture[..len].ends_with(SEQUENCE_END)
}

/// How long one frame is, in ns, by the frame rate the sequence headers
/// `private` state. `None` when they state none.
pub(crate) fn frame_ns(private: &[u8]) -> Option<u64> {
    let [.., rate, _, _, extension] = shape(private)?;
    let (frames, seconds): (u64, u64) = match rate & 0x0F {
        1 => (24_000, 1001),
        2 => (24, 1),
        3 => (25, 1),
        4 => (30_000, 1001),
        5 => (30, 1),
        6 => (50, 1),
        7 => (60_000, 1001),
        8 => (60, 1),
        _ => return None,
    };
    let (n, d) = (u64::from(extension >> 5) + 1, u64::from(extension & 0x1F) + 1);
    Some(1_000_000_000 * seconds * d / (frames * n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::join::synth::mpeg2_sequence;

    #[test]
    fn only_the_picture_s_shape_must_match() {
        let base = shape(&mpeg2_sequence(720, 480, 4, 0x17)).unwrap();
        assert_eq!(shape(&mpeg2_sequence(720, 480, 4, 0x13)), Some(base));
        assert_ne!(shape(&mpeg2_sequence(704, 480, 4, 0x17)), Some(base));
        assert_ne!(shape(&mpeg2_sequence(720, 480, 3, 0x17)), Some(base));
        let whole = mpeg2_sequence(720, 480, 4, 0x17);
        for cut in 0..whole.len() {
            assert_eq!(shape(&whole[..cut]), None);
        }
        assert!(starts_sequence(&whole));
        assert!(!starts_sequence(&[0, 0, 1, 0]));
        assert!(ends_sequence(&[7, 0, 0, 1, 0xB7]) && ends_sequence(&[7, 0, 0, 1, 0xB7, 0, 0]));
        assert!(!ends_sequence(&[]) && !ends_sequence(&[0, 0]) && !ends_sequence(&[0, 0, 1, 0xB7, 7]));
        assert_eq!(frame_ns(&whole), Some(33_366_666));
        assert_eq!(frame_ns(&mpeg2_sequence(720, 576, 3, 0x17)), Some(40_000_000));
    }
}
