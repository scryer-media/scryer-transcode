//! Counts the attached files in a Matroska stream as it goes past, from its
//! header only. ffmpeg's Matroska muxer writes the Attachments element in
//! the header, before the first Cluster, so the count is known once the
//! first Cluster starts. Holds at most one element header (12 bytes); every
//! element body is skipped by count, never kept.

const EBML: u32 = 0x1A45_DFA3;
const SEGMENT: u32 = 0x1853_8067;
const ATTACHMENTS: u32 = 0x1941_A469;
const ATTACHED_FILE: u32 = 0x61A7;
const CLUSTER: u32 = 0x1F43_B675;

/// Longest element header: a 4-byte id and an 8-byte size.
const MAX_HEAD: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    /// Before the Segment.
    Top,
    /// Among the Segment's children.
    Segment,
    /// Among the Attachments' children, with this many body bytes left.
    Attachments(u64),
}

#[derive(Debug)]
pub struct AttachmentScan {
    head: [u8; MAX_HEAD],
    head_len: usize,
    /// Body bytes of the current element still to pass over.
    skip: u64,
    level: Level,
    count: u32,
    /// The first Cluster started: the header is read.
    done: bool,
    /// The stream is not Matroska as this reads it.
    failed: bool,
}

impl Default for AttachmentScan {
    fn default() -> Self {
        Self { head: [0; MAX_HEAD], head_len: 0, skip: 0, level: Level::Top, count: 0, done: false, failed: false }
    }
}

/// An EBML variable-length integer at the start of `b`: its length and its
/// value with the length marker kept (`keep_marker`, element ids) or taken
/// off (sizes; `None` is the reserved all-ones "unknown size"). `Ok(None)`
/// asks for more bytes.
fn vint(b: &[u8], max: usize, keep_marker: bool) -> Result<Option<(usize, Option<u64>)>, ()> {
    let Some(&first) = b.first() else { return Ok(None) };
    let len = first.leading_zeros() as usize + 1;
    if len > max {
        return Err(());
    }
    if b.len() < len {
        return Ok(None);
    }
    let mut v = u64::from(first);
    for &x in &b[1..len] {
        v = (v << 8) | u64::from(x);
    }
    if keep_marker {
        return Ok(Some((len, Some(v))));
    }
    let bits = 7 * len as u32;
    let value = v & ((1u64 << bits) - 1);
    Ok(Some((len, (value != (1u64 << bits) - 1).then_some(value))))
}

impl AttachmentScan {
    /// Read the next bytes of the stream.
    pub fn feed(&mut self, mut b: &[u8]) {
        while !b.is_empty() && !self.done && !self.failed {
            if self.skip > 0 {
                let n = self.skip.min(b.len() as u64);
                self.skip -= n;
                b = &b[n as usize..];
                self.passed(n);
                continue;
            }
            let take = (MAX_HEAD - self.head_len).min(b.len());
            self.head[self.head_len..self.head_len + take].copy_from_slice(&b[..take]);
            let have = self.head_len + take;
            match self.element(have) {
                Err(()) => self.failed = true,
                // The whole of `b` went into the header, which is still not
                // complete.
                Ok(None) => {
                    self.head_len = have;
                    b = &b[take..];
                }
                Ok(Some(used)) => {
                    // Bytes of `b` past the header go back to the stream.
                    b = &b[used - self.head_len..];
                    self.head_len = 0;
                }
            }
        }
    }

    /// Handle the element header in `head[..have]`; the bytes it used, or
    /// `None` when it needs more.
    fn element(&mut self, have: usize) -> Result<Option<usize>, ()> {
        let h = &self.head[..have];
        let Some((id_len, id)) = vint(h, 4, true)? else { return Ok(None) };
        let Some((size_len, size)) = vint(&h[id_len..], 8, false)? else { return Ok(None) };
        let used = id_len + size_len;
        let id = id.unwrap_or_default() as u32;
        match (self.level, id) {
            (Level::Top, EBML) => self.skip = size.ok_or(())?,
            (Level::Top, SEGMENT) => self.level = Level::Segment,
            (Level::Top, _) => return Err(()),
            (Level::Segment, CLUSTER) => self.done = true,
            (Level::Segment, ATTACHMENTS) => {
                let size = size.ok_or(())?;
                self.level = if size == 0 { Level::Segment } else { Level::Attachments(size) };
            }
            (Level::Segment, _) => self.skip = size.ok_or(())?,
            (Level::Attachments(left), id) => {
                let size = size.ok_or(())?;
                // A child runs past its parent: not Matroska as written.
                if (used as u64).saturating_add(size) > left {
                    return Err(());
                }
                if id == ATTACHED_FILE {
                    self.count += 1;
                }
                self.skip = size;
                self.passed(used as u64);
            }
        }
        Ok(Some(used))
    }

    /// `n` more bytes of the Attachments went past. A child never runs past
    /// its parent, so none are left to skip once the Attachments end.
    fn passed(&mut self, n: u64) {
        if let Level::Attachments(left) = self.level {
            let left = left - n;
            self.level = if left == 0 { Level::Segment } else { Level::Attachments(left) };
        }
    }

    /// The count, once the stream has ended: `None` when the header was not
    /// read whole.
    pub fn finish(&self) -> Option<u32> {
        let whole = self.done || (self.level == Level::Segment && self.skip == 0 && self.head_len == 0);
        (whole && !self.failed).then_some(self.count)
    }
}

/// A reader that counts the attached files of the Matroska stream read
/// through it, when asked to.
pub struct Scanned<R> {
    inner: R,
    scan: Option<AttachmentScan>,
}

impl<R> Scanned<R> {
    pub fn new(inner: R, scan: bool) -> Self {
        Self { inner, scan: scan.then(AttachmentScan::default) }
    }

    /// The count, once the stream has been read to its end; `None` when not
    /// asked for or not read whole ([`AttachmentScan::finish`]).
    pub fn count(&self) -> Option<u32> {
        self.scan.as_ref().and_then(AttachmentScan::finish)
    }
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Scanned<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let this = &mut *self;
        let r = std::pin::Pin::new(&mut this.inner).poll_read(cx, buf);
        if let (std::task::Poll::Ready(Ok(())), Some(s)) = (&r, &mut this.scan) {
            s.feed(&buf.filled()[before..]);
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(id: u32, body: &[u8]) -> Vec<u8> {
        let id = id.to_be_bytes();
        let skip = id.iter().take_while(|b| **b == 0).count();
        let mut v = id[skip..].to_vec();
        // An 8-byte size, as ffmpeg writes some.
        v.push(0x01);
        v.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
        v.extend_from_slice(body);
        v
    }

    fn stream(files: usize) -> Vec<u8> {
        let mut attachments = vec![];
        for i in 0..files {
            attachments.extend(el(ATTACHED_FILE, &el(0x466E, format!("f{i}.ttf").as_bytes())));
        }
        let mut segment = el(0x1549_A966, b"info");
        segment.extend(el(0x1654_AE6B, b"tracks"));
        if files > 0 {
            segment.extend(el(ATTACHMENTS, &attachments));
        }
        segment.extend(el(0xEC, &[0; 5]));
        let mut out = el(EBML, b"matroska");
        // An unknown-size Segment, as ffmpeg writes on a pipe.
        out.extend([0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        out.extend(segment);
        out.extend([0x1F, 0x43, 0xB6, 0x75, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        out.extend([0xA3; 64]);
        out
    }

    /// The count is the same however the stream is cut into reads.
    #[test]
    fn counts_attached_files_across_any_read_sizes() {
        for files in [0, 1, 3] {
            let s = stream(files);
            for step in [1, 2, 3, 7, 12, 13, 64, s.len()] {
                let mut scan = AttachmentScan::default();
                for c in s.chunks(step) {
                    scan.feed(c);
                }
                assert_eq!(scan.finish(), Some(files as u32), "{files} files in reads of {step}: {scan:?}");
            }
        }
    }

    /// A stream cut inside its header, or one that is not Matroska, has no
    /// count.
    #[test]
    fn a_header_not_read_whole_has_no_count() {
        let s = stream(2);
        let mut scan = AttachmentScan::default();
        scan.feed(&s[..s.len() / 4]);
        assert_eq!(scan.finish(), None);
        let mut scan = AttachmentScan::default();
        scan.feed(b"RIFF\0\0\0\0WAVE");
        assert_eq!(scan.finish(), None);
        // An empty Segment ends with the header read.
        let mut scan = AttachmentScan::default();
        let mut s = el(EBML, b"m");
        s.extend(el(SEGMENT, &[]));
        scan.feed(&s);
        assert_eq!(scan.finish(), Some(0));
    }
}
