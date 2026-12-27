//! Mapped storage: a pass may name its source as a file the worker's own
//! host can open, when that host mounts the core's media storage. The
//! worker's ffmpeg then reads the file directly instead of reading the
//! source over the link.
//!
//! The core translates its own path through the mapping its administrator
//! set for the worker, and sends the result as a [`MappedSource`] with the
//! pass. Beside the path it sends the file's quick identity proof: its exact
//! size and the BLAKE3 of its head and tail windows ([`windows`],
//! [`read_sample`]). This is the same proof the core keeps for its own
//! files. The worker checks it before it starts ffmpeg; on any difference,
//! or when the file cannot be opened, it reads over the link as before and
//! reports why with one of this module's codes.
//!
//! The proof covers the size and the first and last [`SAMPLE_WINDOW`]
//! bytes only. A file that differs only between those windows passes it.

use std::io::{Read, Seek, SeekFrom};

use serde::{Deserialize, Serialize};

/// The length of each sample window: 1 MiB.
pub const SAMPLE_WINDOW: u64 = 1024 * 1024;
/// Longest [`MappedSource::path`], in bytes.
pub const MAX_PATH_BYTES: usize = 32 * 1024;

/// The source of a pass as a file on the worker's host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappedSource {
    /// The absolute path of the source file as the worker's host sees it
    /// (already translated through the worker's mapping), in the worker
    /// OS's own form. UTF-8: a path that is not cannot travel here.
    pub path: String,
    /// The file's exact size in bytes; the job's source size.
    pub size_bytes: u64,
    /// How many bytes the sample covers: the two windows' lengths added
    /// ([`sample_bytes`] of the size).
    pub sample_bytes: u64,
    /// BLAKE3 of the two windows' bytes, head then tail, as one input.
    pub sample_blake3: [u8; 32],
}

/// The two sample windows of a file of `size` bytes, as `(offset,
/// length)`, head then tail:
///
/// - head: `(0, first_len)` with `first_len = min(size, SAMPLE_WINDOW)`;
/// - tail: `(size - last_len, last_len)` with `last_len = min(size -
///   first_len, SAMPLE_WINDOW)`.
///
/// The windows never overlap. A file of at most [`SAMPLE_WINDOW`] bytes is
/// all head with an empty tail; up to twice that, the tail is what follows
/// the head.
pub fn windows(size: u64) -> [(u64, u64); 2] {
    let first = size.min(SAMPLE_WINDOW);
    let last = (size - first).min(SAMPLE_WINDOW);
    [(0, first), (size - last, last)]
}

/// The bytes the sample of a file of `size` bytes covers.
pub fn sample_bytes(size: u64) -> u64 {
    windows(size).iter().map(|w| w.1).sum()
}

/// The sample of a file of `size` bytes, read from `r` through `buf` (any
/// non-empty length; memory use is `buf`, whatever the file's size):
/// [`sample_bytes`] and the BLAKE3 (plain, unkeyed) of the head window's
/// bytes followed by the tail window's. A window that ends before `size`
/// bytes is an [`std::io::ErrorKind::UnexpectedEof`] error.
pub fn read_sample<R: Read + Seek>(r: &mut R, size: u64, buf: &mut [u8]) -> std::io::Result<(u64, [u8; 32])> {
    if buf.is_empty() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "an empty read buffer"));
    }
    let mut hasher = blake3::Hasher::new();
    for (offset, len) in windows(size) {
        if len == 0 {
            continue;
        }
        r.seek(SeekFrom::Start(offset))?;
        let mut left = len;
        while left > 0 {
            let n = left.min(buf.len() as u64) as usize;
            r.read_exact(&mut buf[..n])?;
            hasher.update(&buf[..n]);
            left -= n as u64;
        }
    }
    Ok((sample_bytes(size), *hasher.finalize().as_bytes()))
}

/// Why a pass that named a mapped source read over the link, or why its
/// mapped read failed. A released code is never renamed or reused; the
/// sentence beside it is for people.
pub mod codes {
    /// The mapped source on the pass is not usable as sent: its path is
    /// empty, too long, holds a NUL, is not absolute on the worker's OS or
    /// has `.` or `..` parts, or its size is not the job's source size, or
    /// its sample length is not the one that size gives.
    pub const INVALID: &str = "MAPPED_INVALID";
    /// The path lies inside the worker's scratch folder, which the worker
    /// deletes from; it never reads a source there.
    pub const IN_SCRATCH: &str = "MAPPED_IN_SCRATCH";
    /// No file at the path (or a part of the path is not a folder).
    pub const NOT_FOUND: &str = "MAPPED_NOT_FOUND";
    /// The path names something other than a regular file (a folder, a
    /// device, a pipe).
    pub const NOT_A_FILE: &str = "MAPPED_NOT_A_FILE";
    /// The worker's user may not read the file.
    pub const PERMISSION_DENIED: &str = "MAPPED_PERMISSION_DENIED";
    /// The file's size is not the source's. Decided without reading it.
    pub const SIZE_DIFFERS: &str = "MAPPED_SIZE_DIFFERS";
    /// The file's size matches but the BLAKE3 of its sample windows does
    /// not.
    pub const SAMPLE_DIFFERS: &str = "MAPPED_SAMPLE_DIFFERS";
    /// Opening or reading the file failed for another reason.
    pub const IO_ERROR: &str = "MAPPED_IO_ERROR";
    /// Checking the file did not finish within the worker's stall bound
    /// (a mount that does not answer).
    pub const TIMED_OUT: &str = "MAPPED_TIMED_OUT";
    /// The file passed its check, but ffmpeg's read of it failed during
    /// the pass, the pass stalled, or the file went away or changed size
    /// before the pass ended. The pass ends `PASS_SOURCE_FAILED` (or
    /// `PASS_STALLED`), and the job's later passes on this worker read over
    /// the link.
    pub const READ_FAILED: &str = "MAPPED_READ_FAILED";
    /// The pass read over the link because a mapped read failed in an
    /// earlier pass of the same job on this worker.
    pub const FAILED_EARLIER: &str = "MAPPED_FAILED_EARLIER";

    pub const ALL: &[&str] =
        &[INVALID, IN_SCRATCH, NOT_FOUND, NOT_A_FILE, PERMISSION_DENIED, SIZE_DIFFERS, SAMPLE_DIFFERS, IO_ERROR, TIMED_OUT, READ_FAILED, FAILED_EARLIER];
}

/// One of [`codes`], typed: why a mapped source is not used, or why its read
/// failed. Its wire form is the code and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MappedFault {
    /// [`codes::INVALID`].
    Invalid,
    /// [`codes::IN_SCRATCH`].
    InScratch,
    /// [`codes::NOT_FOUND`].
    NotFound,
    /// [`codes::NOT_A_FILE`].
    NotAFile,
    /// [`codes::PERMISSION_DENIED`].
    PermissionDenied,
    /// [`codes::SIZE_DIFFERS`].
    SizeDiffers,
    /// [`codes::SAMPLE_DIFFERS`].
    SampleDiffers,
    /// [`codes::IO_ERROR`].
    IoError,
    /// [`codes::TIMED_OUT`].
    TimedOut,
    /// [`codes::READ_FAILED`].
    ReadFailed,
    /// [`codes::FAILED_EARLIER`].
    FailedEarlier,
}

impl MappedFault {
    /// Every fault this build knows.
    pub const ALL: &[MappedFault] = &[
        MappedFault::Invalid,
        MappedFault::InScratch,
        MappedFault::NotFound,
        MappedFault::NotAFile,
        MappedFault::PermissionDenied,
        MappedFault::SizeDiffers,
        MappedFault::SampleDiffers,
        MappedFault::IoError,
        MappedFault::TimedOut,
        MappedFault::ReadFailed,
        MappedFault::FailedEarlier,
    ];

    /// The stable code, as it travels on the wire.
    pub fn code(self) -> &'static str {
        match self {
            MappedFault::Invalid => codes::INVALID,
            MappedFault::InScratch => codes::IN_SCRATCH,
            MappedFault::NotFound => codes::NOT_FOUND,
            MappedFault::NotAFile => codes::NOT_A_FILE,
            MappedFault::PermissionDenied => codes::PERMISSION_DENIED,
            MappedFault::SizeDiffers => codes::SIZE_DIFFERS,
            MappedFault::SampleDiffers => codes::SAMPLE_DIFFERS,
            MappedFault::IoError => codes::IO_ERROR,
            MappedFault::TimedOut => codes::TIMED_OUT,
            MappedFault::ReadFailed => codes::READ_FAILED,
            MappedFault::FailedEarlier => codes::FAILED_EARLIER,
        }
    }

    /// The fault a wire code names; `None` for a code this build does not
    /// know, which a newer worker may send.
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|f| f.code() == code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u64 = SAMPLE_WINDOW;

    fn data(n: u64) -> Vec<u8> {
        (0..n).map(|i| (i % 253) as u8).collect()
    }

    fn sample(d: &[u8], buf: usize) -> (u64, [u8; 32]) {
        read_sample(&mut std::io::Cursor::new(d), d.len() as u64, &mut vec![0u8; buf]).unwrap()
    }

    #[test]
    fn every_fault_keeps_its_released_code() {
        let released = [
            (MappedFault::Invalid, "MAPPED_INVALID"),
            (MappedFault::InScratch, "MAPPED_IN_SCRATCH"),
            (MappedFault::NotFound, "MAPPED_NOT_FOUND"),
            (MappedFault::NotAFile, "MAPPED_NOT_A_FILE"),
            (MappedFault::PermissionDenied, "MAPPED_PERMISSION_DENIED"),
            (MappedFault::SizeDiffers, "MAPPED_SIZE_DIFFERS"),
            (MappedFault::SampleDiffers, "MAPPED_SAMPLE_DIFFERS"),
            (MappedFault::IoError, "MAPPED_IO_ERROR"),
            (MappedFault::TimedOut, "MAPPED_TIMED_OUT"),
            (MappedFault::ReadFailed, "MAPPED_READ_FAILED"),
            (MappedFault::FailedEarlier, "MAPPED_FAILED_EARLIER"),
        ];
        assert_eq!(released.map(|(f, _)| f), MappedFault::ALL, "every fault is listed");
        assert_eq!(released.map(|(_, code)| code), codes::ALL, "every code has its fault");
        for (fault, code) in released {
            assert_eq!(fault.code(), code);
            assert_eq!(MappedFault::from_code(code), Some(fault));
        }
        assert_eq!(MappedFault::from_code("MAPPED_NEW"), None);
    }

    #[test]
    fn codes_are_distinct() {
        let mut all = codes::ALL.to_vec();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), codes::ALL.len());
        assert!(all.iter().all(|c| c.starts_with("MAPPED_") && c.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')));
    }

    #[test]
    fn windows_are_head_and_tail_without_overlap() {
        assert_eq!(windows(0), [(0, 0), (0, 0)]);
        assert_eq!(windows(7), [(0, 7), (7, 0)]);
        assert_eq!(windows(W), [(0, W), (W, 0)]);
        assert_eq!(windows(W + 3), [(0, W), (W, 3)]);
        assert_eq!(windows(2 * W), [(0, W), (W, W)]);
        assert_eq!(windows(3 * W + 5), [(0, W), (2 * W + 5, W)]);
        for size in [0, 1, W - 1, W, W + 1, 2 * W, 3 * W + 7, u64::MAX] {
            let [(ho, hl), (to, tl)] = windows(size);
            assert_eq!(ho, 0);
            assert!(hl <= to && to.checked_add(tl) == Some(size), "{size}");
            assert_eq!(sample_bytes(size), hl + tl);
        }
    }

    /// Fixed vectors for bytes `i % 253`, so the other side's function can
    /// be checked against these on the same inputs.
    #[test]
    fn sample_vectors() {
        let cases: [(u64, u64, &str); 7] = [
            (0, 0, "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"),
            (7, 7, "3f8770f387faad08faa9d8414e9f449ac68e6ff0417f673f602a646a891419fe"),
            (W - 1, W - 1, "8292705d1b942f803248ac5cd2547b6fd6950fbf9f54f380ec3de50cd2a63136"),
            (W, W, "7d5265c52e3d7497a8f8c25ee02bbb4ce5fafc526189e59cf05e9a146e904828"),
            (W + 3, W + 3, "3d733e9f6220ee4a396032cf06f3aba71a84313ad7c90b0c72e31f4d49af0b78"),
            (2 * W, 2 * W, "0987bec7e573da9917f1f8d9a0ae4dbb4d0543d643745908c44189af568c3938"),
            (3 * W + 5, 2 * W, "7ce7ce5d2cf50e04acd1f4f7f1a5f91cf62f151796f1d94df9a7285ac0ab4c01"),
        ];
        for (size, covered, hex) in cases {
            let d = data(size);
            let (n, h) = sample(&d, 64 * 1024 + 3);
            // The definition, spelled out: BLAKE3 of head then tail.
            let first = size.min(W) as usize;
            let last = (size as usize - first).min(W as usize);
            let mut whole = d[..first].to_vec();
            whole.extend_from_slice(&d[d.len() - last..]);
            assert_eq!((n, h), (covered, *blake3::hash(&whole).as_bytes()), "{size}");
            for b in [1, 4096, 3 << 20] {
                assert_eq!(sample(&d, b), (n, h), "{size} through {b}");
            }
            assert_eq!(crate::crypto::hex(&h), hex, "{size}");
        }
    }

    /// What the proof catches and, stated so nobody assumes more, what it
    /// does not: a change between the two windows.
    #[test]
    fn the_proof_covers_head_and_tail_only() {
        let size = 3 * W + 5;
        let d = data(size);
        let base = sample(&d, 1 << 16);
        let mut tail = d.clone();
        tail[(size - 3) as usize] ^= 0xff;
        assert_ne!(sample(&tail, 1 << 16), base, "a byte changed in the tail window");
        let mut head = d.clone();
        head[5] ^= 1;
        assert_ne!(sample(&head, 1 << 16), base, "a byte changed in the head window");
        let mut other_tail = d.clone();
        for b in &mut other_tail[(size - W) as usize..] {
            *b = 0;
        }
        assert_ne!(sample(&other_tail, 1 << 16), base, "same size and head, a different tail");
        let mut middle = d.clone();
        middle[(size / 2) as usize] ^= 0xff;
        assert_eq!(sample(&middle, 1 << 16), base, "a change only between the windows passes the proof");

        let e = read_sample(&mut std::io::Cursor::new(&d[..100]), 101, &mut [0u8; 64]).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof);
        assert!(read_sample(&mut std::io::Cursor::new(&d[..100]), 100, &mut []).is_err());
    }

    /// An older worker ignores the field; a pass without it decodes as
    /// before and is written without it. The digest travels as 32 bytes.
    #[test]
    fn passes_carry_the_mapped_source_compatibly() {
        use crate::messages::{PassSpec, Push};
        use scryer_transcode_command::{SideTrack, Source, SourceFormat};
        let spec = PassSpec {
            threads: None,
            source: Some(Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None, video_codec: None }),
            disc_read: None,
            title_read: None,
            range_read: None,
            stills: None,
            preview_clip: None,
            menu_text: None,
            video: None,
            tracks: vec![SideTrack::Copy {
                stream: 0,
                stream_id: None,
                drop_before: None,
                subtitle: None,
                title: Default::default(),
                default: Default::default(),
            }],
            attachments: false,
            covers: false,
            kind: Default::default(),
            audio_arguments: Vec::new(),
            length_us: None,
            compare: None,
        };
        let mut digest = [0u8; 32];
        digest[0] = 1;
        digest[31] = 255;
        let mapped = MappedSource { path: "/mnt/media/a b/-x:y.mkv".into(), size_bytes: 9, sample_bytes: 9, sample_blake3: digest };
        let p = Push::Pass {
            menu_language: None,
            early_previews: false,
            title: None,
            job: "j".into(),
            run: 1,
            spec: Box::new(spec.clone()),
            keep_from: None,
            mapped: Some(mapped.clone()),
            resume: None,
        };
        let json = serde_json::to_string(&p).unwrap();
        let bytes = format!("[1{}{}]", ",0".repeat(30), ",255");
        assert!(json.contains(&format!(r#""mapped":{{"path":"/mnt/media/a b/-x:y.mkv","size_bytes":9,"sample_bytes":9,"sample_blake3":{bytes}}}"#)), "{json}");
        assert_eq!(serde_json::from_str::<Push>(&json).unwrap(), p);
        // A digest of another length is refused, not padded.
        let short = json.replacen(&bytes, "[1,2,3]", 1);
        assert!(serde_json::from_str::<Push>(&short).is_err());
        let old = Push::Pass {
            menu_language: None,
            early_previews: false,
            title: None,
            job: "j".into(),
            run: 1,
            spec: Box::new(spec),
            keep_from: None,
            mapped: None,
            resume: None,
        };
        let json = serde_json::to_string(&old).unwrap();
        assert!(!json.contains("mapped"), "{json}");
        assert_eq!(serde_json::from_str::<Push>(&json).unwrap(), old);
        // Fields a newer core adds inside the mapped source are ignored.
        let newer = json.replacen(
            r#""push":"pass""#,
            &format!(r#""push":"pass","mapped":{{"path":"/m","size_bytes":1,"sample_bytes":1,"sample_blake3":{bytes},"extra":3}},"also":true"#),
            1,
        );
        let Push::Pass { mapped: Some(m), .. } = serde_json::from_str::<Push>(&newer).unwrap() else { panic!("{newer}") };
        assert_eq!(m.path, "/m");
    }
}
