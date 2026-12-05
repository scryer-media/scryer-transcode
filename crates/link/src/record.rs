//! The record layer: AES-256-GCM records over a byte stream.
//!
//! A record is `u32 length || AES-256-GCM(plaintext) || tag`. The nonce is
//! the record counter of that direction and is never sent; the AAD binds the
//! length, the counter and the direction. A tampered record fails its tag; a
//! replayed, dropped or reordered one is opened with the wrong counter and
//! fails too. After a failure the stream stays failed.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, ready};

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use zeroize::Zeroizing;

/// Largest plaintext in one record.
pub const MAX_RECORD: usize = 64 * 1024;
/// AES-GCM tag length.
pub const TAG: usize = 16;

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
    body: Vec<u8>,
    body_got: usize,
    plain: Vec<u8>,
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
            rx: Rx {
                cipher: Aes256Gcm::new_from_slice(&recv_key[..]).expect("32-byte key"),
                dir: send_dir.other(),
                ctr: 0,
                hdr: [0; 4],
                hdr_got: 0,
                body: Vec::new(),
                body_got: 0,
                plain: Vec::new(),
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

    fn seal(&mut self, plain: &[u8]) -> io::Result<()> {
        if self.tx.ctr == u64::MAX {
            return Err(io::Error::other("record counter exhausted"));
        }
        let len = (plain.len() + TAG) as u32;
        let ct = self
            .tx
            .cipher
            .encrypt(&nonce(self.tx.ctr).into(), Payload { msg: plain, aad: &aad(len, self.tx.ctr, self.tx.dir) })
            .map_err(|_| io::Error::other("seal failed"))?;
        debug_assert_eq!(ct.len(), len as usize);
        self.tx.out.extend_from_slice(&len.to_be_bytes());
        self.tx.out.extend_from_slice(&ct);
        self.tx.ctr += 1;
        Ok(())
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
            if rx.pos < rx.plain.len() {
                let n = buf.remaining().min(rx.plain.len() - rx.pos);
                buf.put_slice(&rx.plain[rx.pos..rx.pos + n]);
                rx.pos += n;
                return Poll::Ready(Ok(()));
            }
            if rx.eof {
                return Poll::Ready(Ok(()));
            }
            while rx.hdr_got < 4 {
                let mut rb = ReadBuf::new(&mut rx.hdr[rx.hdr_got..]);
                ready!(Pin::new(&mut me.io).poll_read(cx, &mut rb))?;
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
                ready!(Pin::new(&mut me.io).poll_read(cx, &mut rb))?;
                let n = rb.filled().len();
                if n == 0 {
                    return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
                }
                rx.body_got += n;
            }
            if rx.ctr == u64::MAX {
                rx.broken = true;
                return Poll::Ready(Err(bad("record counter exhausted")));
            }
            let opened = rx.cipher.decrypt(&nonce(rx.ctr).into(), Payload { msg: &rx.body, aad: &aad(len as u32, rx.ctr, rx.dir) });
            match opened {
                Ok(p) => {
                    rx.plain = p;
                    rx.pos = 0;
                    rx.ctr += 1;
                    rx.hdr_got = 0;
                    rx.body_got = 0;
                }
                Err(_) => {
                    rx.broken = true;
                    return Poll::Ready(Err(bad("record failed authentication (tampered, replayed or reordered)")));
                }
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> SecureStream<S> {
    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.tx.pos < self.tx.out.len() {
            let n = ready!(Pin::new(&mut self.io).poll_write(cx, &self.tx.out[self.tx.pos..]))?;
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

impl<S: AsyncWrite + Unpin> AsyncWrite for SecureStream<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        ready!(me.poll_drain(cx))?;
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let n = buf.len().min(MAX_RECORD);
        me.seal(&buf[..n])?;
        // Push what the socket takes now; the rest goes on the next write or flush.
        if let Poll::Ready(Err(e)) = me.poll_drain(cx) {
            return Poll::Ready(Err(e));
        }
        Poll::Ready(Ok(n))
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        ready!(me.poll_drain(cx))?;
        Pin::new(&mut me.io).poll_flush(cx)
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

    async fn write_records(w2c: [u8; 32], c2w: [u8; 32], msgs: &[&[u8]]) -> Vec<Vec<u8>> {
        let mut s = SecureStream::new(Vec::<u8>::new(), w2c, Direction::WorkerToCore, c2w);
        for m in msgs {
            s.write_all(m).await.unwrap();
            s.flush().await.unwrap();
        }
        let wire = s.into_inner();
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

    #[test]
    fn record_lengths_are_bounded_before_any_body_is_read() {
        assert!(check_record_len(0u32.to_be_bytes()).is_err());
        assert!(check_record_len(((MAX_RECORD + TAG + 1) as u32).to_be_bytes()).is_err());
        assert!(check_record_len(u32::MAX.to_be_bytes()).is_err());
        assert_eq!(check_record_len((TAG as u32).to_be_bytes()).unwrap(), TAG);
    }
}
