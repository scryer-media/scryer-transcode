//! The record layer: AES-256-GCM records over a byte stream.
//!
//! A record is `u32 length || AES-256-GCM(plaintext) || tag`. The nonce is
//! the record counter of that direction and is never sent; the AAD binds the
//! length, the counter and the direction. A tampered record fails its tag; a
//! replayed, dropped or reordered one is opened with the wrong counter and
//! fails too. After a failure the stream stays failed.
//!
//! A write that has to wait for the peer takes in what the peer sent
//! meanwhile ([`MAX_AHEAD`]). h2 stops reading while a ping, or the answer
//! to one, waits behind a frame the transport has no room for; with both
//! ends there at once, each would wait for the other to read.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, ready};

use aes_gcm::{AeadInOut, Aes256Gcm, KeyInit, Tag};
use bytes::{Buf, BufMut, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use zeroize::Zeroizing;

/// Largest plaintext in one record.
pub const MAX_RECORD: usize = 64 * 1024;
/// AES-GCM tag length.
pub const TAG: usize = 16;

/// Most bytes taken in ahead of the reader while a write waits. A peer that
/// keeps to its h2 flow control has no more than the connection's window of
/// data under way; the rest is room for headers and record overhead.
pub const MAX_AHEAD: usize = crate::api::H2_WINDOW as usize + (1 << 20);
/// How much is asked of the transport at a time when reading ahead.
const AHEAD_STEP: usize = MAX_RECORD;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Direction {
    WorkerToCore = 1,
    CoreToWorker = 2,
}

impl Direction {
    fn other(self) -> Self {
        match self {
            Self::WorkerToCore => Self::CoreToWorker,
            Self::CoreToWorker => Self::WorkerToCore,
        }
    }
}

struct Rx {
    cipher: Aes256Gcm,
    dir: Direction,
    ctr: u64,
    hdr: [u8; 4],
    hdr_got: usize,
    /// The record being read; once opened, its first `plain_len` bytes are
    /// the plaintext.
    body: Vec<u8>,
    body_got: usize,
    plain_len: usize,
    pos: usize,
    eof: bool,
    broken: bool,
}

struct Tx {
    cipher: Aes256Gcm,
    dir: Direction,
    ctr: u64,
    out: Vec<u8>,
    pos: usize,
}

// Sealing and opening are on `Rx` and `Tx`, not on `SecureStream<S>`: code
// that is not generic is compiled in this crate, with this crate's
// optimization level. Of a generic method the crate that names `S` makes its
// own copy, cipher included, and an application built without optimization
// then moves a few megabytes a second whatever this crate is built with.

impl Rx {
    /// Open the whole record in `body` where it lies: the plaintext is its
    /// first `len - TAG` bytes, served from there until the next record.
    fn open(&mut self) -> io::Result<()> {
        if self.ctr == u64::MAX {
            self.broken = true;
            return Err(bad("record counter exhausted"));
        }
        let len = self.body.len();
        let (msg, tag) = self.body.split_at_mut(len - TAG);
        let tag = Tag::try_from(&*tag).expect("the body ends in a whole tag");
        let opened = self.cipher.decrypt_inout_detached(&nonce(self.ctr).into(), &aad(len as u32, self.ctr, self.dir), msg.into(), &tag);
        if opened.is_err() {
            self.broken = true;
            return Err(bad("record failed authentication (tampered, replayed or reordered)"));
        }
        self.plain_len = len - TAG;
        self.pos = 0;
        self.ctr += 1;
        self.hdr_got = 0;
        self.body_got = 0;
        Ok(())
    }
}

impl Tx {
    /// Append one record for `plain` to the send buffer: the length, the
    /// plaintext copied in and encrypted where it lies, then the tag. The
    /// buffer keeps its capacity between records.
    fn seal(&mut self, plain: &[u8]) -> io::Result<()> {
        if self.ctr == u64::MAX {
            return Err(io::Error::other("record counter exhausted"));
        }
        let len = (plain.len() + TAG) as u32;
        let start = self.out.len();
        self.out.extend_from_slice(&len.to_be_bytes());
        self.out.extend_from_slice(plain);
        let sealed = self.cipher.encrypt_inout_detached(&nonce(self.ctr).into(), &aad(len, self.ctr, self.dir), (&mut self.out[start + 4..]).into());
        let tag = match sealed {
            Ok(tag) => tag,
            Err(_) => {
                self.out.truncate(start);
                return Err(io::Error::other("seal failed"));
            }
        };
        self.out.extend_from_slice(&tag);
        debug_assert_eq!(self.out.len() - start, 4 + len as usize);
        self.ctr += 1;
        Ok(())
    }
}

/// Sealed bytes taken from the transport before the reader asked for them.
/// Empty, and without a buffer, unless a write had to wait.
#[derive(Default)]
struct Ahead {
    buf: BytesMut,
    /// The transport failed while reading ahead: the reader hears of it
    /// after the bytes that came before.
    failed: Option<io::Error>,
}

impl Ahead {
    /// Take in what the transport has, up to [`MAX_AHEAD`]. Unless that
    /// much is held or the transport ended, the task is woken when more
    /// arrives.
    fn fill<S: AsyncRead + Unpin>(&mut self, io: &mut S, cx: &mut Context<'_>) {
        while self.failed.is_none() && self.buf.len() < MAX_AHEAD {
            self.buf.reserve(AHEAD_STEP);
            // `read_buf` keeps nothing between polls: dropped while it
            // waits, it has taken nothing.
            let left = MAX_AHEAD - self.buf.len();
            let mut room = (&mut self.buf).limit(left);
            match std::pin::pin!(io.read_buf(&mut room)).poll(cx) {
                Poll::Ready(Ok(0)) | Poll::Pending => break,
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(e)) => self.failed = Some(e),
            }
        }
        if self.buf.is_empty() {
            self.buf = BytesMut::new();
        }
    }

    /// Read what was taken in, then from the transport itself.
    fn poll_read<S: AsyncRead + Unpin>(&mut self, io: &mut S, cx: &mut Context<'_>, out: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if !self.buf.is_empty() {
            let n = out.remaining().min(self.buf.len());
            out.put_slice(&self.buf[..n]);
            self.buf.advance(n);
            if self.buf.is_empty() {
                self.buf = BytesMut::new();
            }
            return Poll::Ready(Ok(()));
        }
        if let Some(e) = self.failed.take() {
            return Poll::Ready(Err(e));
        }
        Pin::new(io).poll_read(cx, out)
    }
}

fn nonce(ctr: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&ctr.to_be_bytes());
    n
}

fn aad(len: u32, ctr: u64, dir: Direction) -> [u8; 13] {
    let mut a = [0u8; 13];
    a[..4].copy_from_slice(&len.to_be_bytes());
    a[4..12].copy_from_slice(&ctr.to_be_bytes());
    a[12] = dir as u8;
    a
}

fn bad(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// What a received record header says, before any of its body is read.
/// Exposed for the fuzz targets.
pub fn check_record_len(header: [u8; 4]) -> Result<usize, io::Error> {
    let len = u32::from_be_bytes(header) as usize;
    if !(TAG..=MAX_RECORD + TAG).contains(&len) {
        return Err(bad("record length out of range"));
    }
    Ok(len)
}

/// AES-256-GCM records over a byte stream, as `AsyncRead + AsyncWrite`.
pub struct SecureStream<S> {
    io: S,
    ahead: Ahead,
    rx: Rx,
    tx: Tx,
}

impl<S> SecureStream<S> {
    /// `send_key` seals what this side writes in `send_dir`; `recv_key`
    /// opens what it reads.
    pub fn new(io: S, send_key: [u8; 32], send_dir: Direction, recv_key: [u8; 32]) -> Self {
        let send_key = Zeroizing::new(send_key);
        let recv_key = Zeroizing::new(recv_key);
        Self {
            io,
            ahead: Ahead::default(),
            rx: Rx {
                cipher: Aes256Gcm::new_from_slice(&recv_key[..]).expect("32-byte key"),
                dir: send_dir.other(),
                ctr: 0,
                hdr: [0; 4],
                hdr_got: 0,
                body: Vec::new(),
                body_got: 0,
                plain_len: 0,
                pos: 0,
                eof: false,
                broken: false,
            },
            tx: Tx { cipher: Aes256Gcm::new_from_slice(&send_key[..]).expect("32-byte key"), dir: send_dir, ctr: 0, out: Vec::new(), pos: 0 },
        }
    }

    pub fn get_ref(&self) -> &S {
        &self.io
    }

    /// The transport underneath, for tests that inspect the wire.
    pub fn into_inner(self) -> S {
        self.io
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for SecureStream<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        let rx = &mut me.rx;
        loop {
            if rx.broken {
                return Poll::Ready(Err(bad("record stream failed authentication earlier")));
            }
            if rx.pos < rx.plain_len {
                let n = buf.remaining().min(rx.plain_len - rx.pos);
                buf.put_slice(&rx.body[rx.pos..rx.pos + n]);
                rx.pos += n;
                return Poll::Ready(Ok(()));
            }
            if rx.eof {
                return Poll::Ready(Ok(()));
            }
            while rx.hdr_got < 4 {
                let mut rb = ReadBuf::new(&mut rx.hdr[rx.hdr_got..]);
                ready!(me.ahead.poll_read(&mut me.io, cx, &mut rb))?;
                let n = rb.filled().len();
                if n == 0 {
                    if rx.hdr_got == 0 {
                        rx.eof = true;
                        return Poll::Ready(Ok(()));
                    }
                    return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
                }
                rx.hdr_got += n;
            }
            let len = match check_record_len(rx.hdr) {
                Ok(l) => l,
                Err(e) => {
                    rx.broken = true;
                    return Poll::Ready(Err(e));
                }
            };
            if rx.body.len() != len {
                rx.body.resize(len, 0);
            }
            while rx.body_got < len {
                let mut rb = ReadBuf::new(&mut rx.body[rx.body_got..]);
                ready!(me.ahead.poll_read(&mut me.io, cx, &mut rb))?;
                let n = rb.filled().len();
                if n == 0 {
                    return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
                }
                rx.body_got += n;
            }
            rx.open()?;
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> SecureStream<S> {
    /// `wait` of a write or a flush, reading ahead when it has to wait.
    fn or_read_ahead<T>(&mut self, cx: &mut Context<'_>, wait: Poll<T>) -> Poll<T> {
        if wait.is_pending() {
            self.ahead.fill(&mut self.io, cx);
        }
        wait
    }

    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.tx.pos < self.tx.out.len() {
            let wrote = Pin::new(&mut self.io).poll_write(cx, &self.tx.out[self.tx.pos..]);
            let n = ready!(self.or_read_ahead(cx, wrote))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.tx.pos += n;
        }
        self.tx.out.clear();
        self.tx.pos = 0;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for SecureStream<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        ready!(me.poll_drain(cx))?;
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let n = buf.len().min(MAX_RECORD);
        me.tx.seal(&buf[..n])?;
        // Push what the socket takes now; the rest goes on the next write or flush.
        if let Poll::Ready(Err(e)) = me.poll_drain(cx) {
            return Poll::Ready(Err(e));
        }
        Poll::Ready(Ok(n))
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        ready!(me.poll_drain(cx))?;
        let flushed = Pin::new(&mut me.io).poll_flush(cx);
        me.or_read_ahead(cx, flushed)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        ready!(me.poll_drain(cx))?;
        Pin::new(&mut me.io).poll_shutdown(cx)
    }
}

/// Bytes on the wire in each direction, handshake included.
#[derive(Debug, Default)]
pub struct WireCounters {
    pub rx: AtomicU64,
    pub tx: AtomicU64,
}

impl WireCounters {
    pub fn get(&self) -> (u64, u64) {
        (self.rx.load(Ordering::Relaxed), self.tx.load(Ordering::Relaxed))
    }
}

/// Counts what passes through an I/O object.
pub struct Counted<S> {
    pub io: S,
    pub counters: Arc<WireCounters>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Counted<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        let before = buf.filled().len();
        ready!(Pin::new(&mut me.io).poll_read(cx, buf))?;
        me.counters.rx.fetch_add((buf.filled().len() - before) as u64, Ordering::Relaxed);
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Counted<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        let n = ready!(Pin::new(&mut me.io).poll_write(cx, buf))?;
        me.counters.tx.fetch_add(n as u64, Ordering::Relaxed);
        Poll::Ready(Ok(n))
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::random;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Neither names a stream type, so both are compiled in this crate and
    /// not again, unoptimized, in an application's development build.
    #[test]
    fn sealing_and_opening_do_not_depend_on_the_stream() {
        let _: fn(&mut Tx, &[u8]) -> io::Result<()> = Tx::seal;
        let _: fn(&mut Rx) -> io::Result<()> = Rx::open;
    }

    async fn write_records(w2c: [u8; 32], c2w: [u8; 32], msgs: &[&[u8]]) -> Vec<Vec<u8>> {
        let mut s = SecureStream::new(tokio::io::join(tokio::io::empty(), Vec::<u8>::new()), w2c, Direction::WorkerToCore, c2w);
        for m in msgs {
            s.write_all(m).await.unwrap();
            s.flush().await.unwrap();
        }
        let wire = s.into_inner().into_inner().1;
        let mut out = Vec::new();
        let mut at = 0;
        while at < wire.len() {
            let len = u32::from_be_bytes(wire[at..at + 4].try_into().unwrap()) as usize;
            out.push(wire[at..at + 4 + len].to_vec());
            at += 4 + len;
        }
        out
    }

    async fn read_all(w2c: [u8; 32], c2w: [u8; 32], wire: Vec<u8>) -> io::Result<Vec<u8>> {
        let mut r = SecureStream::new(wire.as_slice(), c2w, Direction::CoreToWorker, w2c);
        let mut out = Vec::new();
        r.read_to_end(&mut out).await?;
        Ok(out)
    }

    #[tokio::test]
    async fn records_round_trip() {
        let (a, b) = (random(), random());
        let recs = write_records(a, b, &[b"one", b"two", b"three"]).await;
        assert_eq!(recs.len(), 3);
        assert_eq!(read_all(a, b, recs.concat()).await.unwrap(), b"onetwothree");
    }

    #[tokio::test]
    async fn large_writes_split_into_bounded_records() {
        let (a, b) = (random(), random());
        let big = vec![7u8; MAX_RECORD * 2 + 5];
        let recs = write_records(a, b, &[&big]).await;
        assert_eq!(recs.len(), 3);
        assert!(recs.iter().all(|r| r.len() <= 4 + MAX_RECORD + TAG));
        assert_eq!(read_all(a, b, recs.concat()).await.unwrap(), big);
    }

    #[tokio::test]
    async fn tampered_record_fails() {
        let (a, b) = (random(), random());
        let mut recs = write_records(a, b, &[b"one", b"two", b"three"]).await;
        recs[1][6] ^= 0x01;
        let err = read_all(a, b, recs.concat()).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let mut recs = write_records(a, b, &[b"one", b"two"]).await;
        let mut wire = recs.remove(0);
        let len = u32::from_be_bytes(wire[..4].try_into().unwrap()) - 1;
        wire[..4].copy_from_slice(&len.to_be_bytes());
        wire.truncate(wire.len() - 1);
        assert!(read_all(a, b, wire).await.is_err());
    }

    #[tokio::test]
    async fn replayed_and_reordered_records_fail() {
        let (a, b) = (random(), random());
        let recs = write_records(a, b, &[b"one", b"two", b"three"]).await;
        let replay = [recs[0].clone(), recs[1].clone(), recs[1].clone(), recs[2].clone()].concat();
        assert_eq!(read_all(a, b, replay).await.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(read_all(a, b, recs[1].clone()).await.is_err());
        let reorder = [recs[0].clone(), recs[2].clone(), recs[1].clone()].concat();
        assert_eq!(read_all(a, b, reorder).await.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn a_record_reflected_to_its_sender_does_not_open() {
        let (a, b) = (random(), random());
        let wire = write_records(a, b, &[b"one"]).await.concat();
        let mut r = SecureStream::new(wire.as_slice(), a, Direction::WorkerToCore, b);
        let mut out = Vec::new();
        assert!(r.read_to_end(&mut out).await.is_err());
    }

    /// The wire is exactly `length || AES-256-GCM(plaintext) || tag` per
    /// record, with the counter nonce and the length, counter and direction
    /// in the AAD, as a one-shot `Aead::encrypt` of each record gives it,
    /// for seeded keys and messages around every size boundary; it reads
    /// back whole, and after one bad record every later read fails too.
    #[tokio::test]
    async fn wire_bytes_match_the_record_format_for_seeded_input() {
        use aes_gcm::aead::{Aead, Payload};
        let (a, b) = ([0x11u8; 32], [0x22u8; 32]);
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        };
        let sizes = [1, 15, 16, 17, 4096, MAX_RECORD - 1, MAX_RECORD, MAX_RECORD + 1, 3 * MAX_RECORD + 7, 2];
        let msgs: Vec<Vec<u8>> = sizes.iter().map(|&n| (0..n).map(|_| next()).collect()).collect();

        let cipher = Aes256Gcm::new_from_slice(&a).unwrap();
        let mut expected = Vec::new();
        for (ctr, chunk) in (0u64..).zip(msgs.iter().flat_map(|m| m.chunks(MAX_RECORD))) {
            let len = (chunk.len() + TAG) as u32;
            let ct = cipher.encrypt(&nonce(ctr).into(), Payload { msg: chunk, aad: &aad(len, ctr, Direction::WorkerToCore) }).unwrap();
            expected.extend_from_slice(&len.to_be_bytes());
            expected.extend_from_slice(&ct);
        }
        let refs: Vec<&[u8]> = msgs.iter().map(Vec::as_slice).collect();
        let wire = write_records(a, b, &refs).await.concat();
        assert_eq!(wire.len(), expected.len());
        assert!(wire == expected, "the wire bytes differ from the record format");
        assert_eq!(read_all(a, b, wire.clone()).await.unwrap(), msgs.concat());

        // Read through small buffers, then hit a tampered record: that read
        // and every one after it fails.
        let mut bad = wire;
        let second = 4 + msgs[0].len() + TAG;
        bad[second + 4] ^= 0x80;
        let mut r = SecureStream::new(bad.as_slice(), b, Direction::CoreToWorker, a);
        let mut got = [0u8; 7];
        let mut out = Vec::new();
        let err = loop {
            match r.read(&mut got).await {
                Ok(0) => panic!("read past a tampered record"),
                Ok(n) => out.extend_from_slice(&got[..n]),
                Err(e) => break e,
            }
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(out, msgs[0]);
        for _ in 0..3 {
            assert_eq!(r.read(&mut got).await.unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn record_lengths_are_bounded_before_any_body_is_read() {
        assert!(check_record_len(0u32.to_be_bytes()).is_err());
        assert!(check_record_len(((MAX_RECORD + TAG + 1) as u32).to_be_bytes()).is_err());
        assert!(check_record_len(u32::MAX.to_be_bytes()).is_err());
        assert_eq!(check_record_len((TAG as u32).to_be_bytes()).unwrap(), TAG);
    }

    /// Never takes a write; gives `left` bytes counting up from zero, then
    /// fails once and ends.
    struct Unwritable {
        left: usize,
        given: usize,
        failed: bool,
    }

    impl AsyncRead for Unwritable {
        fn poll_read(mut self: Pin<&mut Self>, _: &mut Context<'_>, out: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
            if self.left == 0 {
                return Poll::Ready(if std::mem::replace(&mut self.failed, true) { Ok(()) } else { Err(io::ErrorKind::ConnectionReset.into()) });
            }
            let n = out.remaining().min(self.left);
            let from = self.given;
            out.put_slice(&(from..from + n).map(|i| i as u8).collect::<Vec<_>>());
            (self.left, self.given) = (self.left - n, from + n);
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for Unwritable {
        fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
            Poll::Pending
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    /// What a waiting write takes in is bounded, comes back in order before
    /// anything newer, and gives its buffer back once read; a failure met
    /// on the way is heard after the bytes before it.
    #[test]
    fn reading_ahead_is_bounded_and_keeps_the_order() {
        let cx = &mut Context::from_waker(std::task::Waker::noop());
        let total = MAX_AHEAD + 1000;
        let mut s = SecureStream::new(Unwritable { left: total, given: 0, failed: false }, [1; 32], Direction::WorkerToCore, [2; 32]);
        assert!(Pin::new(&mut s).poll_flush(cx).is_pending());
        for _ in 0..3 {
            assert!(Pin::new(&mut s).poll_flush(cx).is_pending());
            assert_eq!(s.ahead.buf.len(), MAX_AHEAD);
        }
        let mut at = 0;
        let mut chunk = vec![0u8; 100_000];
        let failure = loop {
            let mut rb = ReadBuf::new(&mut chunk);
            match s.ahead.poll_read(&mut s.io, cx, &mut rb) {
                Poll::Ready(Ok(())) => {
                    assert!(rb.filled().iter().enumerate().all(|(i, b)| *b == (at + i) as u8), "in order from byte {at}");
                    at += rb.filled().len();
                }
                Poll::Ready(Err(e)) => break e,
                Poll::Pending => panic!("the transport always answers"),
            }
            // Half way, another wait takes in the rest and meets the failure.
            if at > total / 2 {
                assert!(Pin::new(&mut s).poll_flush(cx).is_pending());
            }
        };
        assert_eq!((at, failure.kind()), (total, io::ErrorKind::ConnectionReset));
        assert_eq!(s.ahead.buf.capacity(), 0);
    }

    /// Polls `f` once, outside any wake-up.
    fn poll_once<T>(f: impl Future<Output = T>) -> Poll<T> {
        std::pin::pin!(f).poll(&mut Context::from_waker(std::task::Waker::noop()))
    }

    async fn whole(mut body: h2::RecvStream) -> usize {
        let mut n = 0;
        while let Some(chunk) = body.data().await {
            let len = chunk.unwrap().len();
            body.flow_control().release_capacity(len).unwrap();
            n += len;
        }
        n
    }

    /// Both ends are in the middle of a large body the transport has no room
    /// for when their pings fall due. h2 writes a ping (or the answer to
    /// one) before it reads on, so neither end takes what the other is
    /// stuck writing unless this layer does.
    #[tokio::test(start_paused = true)]
    async fn pings_due_while_both_ends_write_large_bodies_do_not_stop_the_link() {
        const BODY: usize = 1 << 20;
        let (a, b) = (random(), random());
        let (worker_io, core_io) = tokio::io::duplex(64 * 1024);
        let worker_io = SecureStream::new(worker_io, a, Direction::WorkerToCore, b);
        let core_io = SecureStream::new(core_io, b, Direction::CoreToWorker, a);
        let (worker, core) = tokio::join!(
            crate::accept::h2_client_builder().handshake::<_, bytes::Bytes>(worker_io),
            crate::accept::h2_server_builder().handshake::<_, bytes::Bytes>(core_io)
        );
        let ((mut send, mut worker), mut core) = (worker.unwrap(), core.unwrap());
        let (mut worker_pings, mut core_pings) = (worker.ping_pong().unwrap(), core.ping_pong().unwrap());
        let request = || http::Request::post("https://core/x").body(()).unwrap();

        let (read, _) = send.send_request(request(), true).unwrap();
        let mut respond = tokio::select! {
            r = core.accept() => r.unwrap().unwrap().1,
            r = &mut worker => panic!("the connection ended: {r:?}"),
        };
        // The answer to a ping comes after the settings of both ends.
        tokio::select! {
            r = worker_pings.ping(h2::Ping::opaque()) => { r.unwrap(); }
            _ = core.accept() => panic!("no other request was sent"),
            r = &mut worker => panic!("the connection ended: {r:?}"),
        }

        // A source read's answer goes down while an upload block goes up.
        let mut down = respond.send_response(http::Response::new(()), false).unwrap();
        down.send_data(vec![1u8; BODY].into(), true).unwrap();
        let (_put, mut up) = send.send_request(request(), false).unwrap();
        up.send_data(vec![2u8; BODY].into(), true).unwrap();
        assert!(poll_once(&mut worker).is_pending());
        let Poll::Ready(Some(Ok((put, _respond)))) = poll_once(core.accept()) else { panic!("the upload's head arrived") };
        worker_pings.send_ping(h2::Ping::opaque()).unwrap();
        core_pings.send_ping(h2::Ping::opaque()).unwrap();

        let done = async {
            let (down, up, ..) = tokio::join!(
                async { whole(read.await.unwrap().into_body()).await },
                whole(put.into_body()),
                async { std::future::poll_fn(|cx| worker_pings.poll_pong(cx)).await.unwrap() },
                async { std::future::poll_fn(|cx| core_pings.poll_pong(cx)).await.unwrap() },
            );
            assert_eq!((down, up), (BODY, BODY));
        };
        // The clock only moves once nothing can: a stopped link fails here.
        tokio::time::timeout(crate::accept::ServeLimits::default().ping_timeout, async {
            tokio::select! {
                () = done => {}
                r = &mut worker => panic!("the connection ended: {r:?}"),
                _ = core.accept() => panic!("no other request was sent"),
            }
        })
        .await
        .expect("the bodies and the pings go through");
    }
}
