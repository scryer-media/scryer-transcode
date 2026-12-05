//! Shared pieces of the fuzz targets.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// A transport that yields the fuzz input once and swallows writes.
pub struct Wire<'a> {
    pub data: &'a [u8],
    /// Most bytes handed out per read, to exercise partial reads.
    pub step: usize,
}

impl AsyncRead for Wire<'_> {
    fn poll_read(mut self: Pin<&mut Self>, _: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let n = buf.remaining().min(self.data.len()).min(self.step.max(1));
        buf.put_slice(&self.data[..n]);
        self.data = &self.data[n..];
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Wire<'_> {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// A transport that flips bits of one byte of what it reads, at byte `at`
/// of the stream, and passes writes through: a tampering hop between two
/// peers.
pub struct Tamper<S> {
    pub io: S,
    pub at: usize,
    pub mask: u8,
    /// Bytes read so far.
    pub read: usize,
    /// Set once a byte was changed.
    pub hit: std::rc::Rc<std::cell::Cell<bool>>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Tamper<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.io).poll_read(cx, buf);
        if r.is_ready() {
            let got = buf.filled().len() - before;
            let (start, at, mask) = (self.read, self.at, self.mask);
            if mask != 0 && (start..start + got).contains(&at) {
                buf.filled_mut()[before + at - start] ^= mask;
                self.hit.set(true);
            }
            self.read += got;
        }
        r
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Tamper<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// A single-threaded runtime with timers, built once per process.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_current_thread().enable_time().build().expect("runtime"))
}

/// A single-threaded runtime whose clock is paused: when every task waits,
/// time jumps to the next timer, so a stalled exchange times out at once.
pub fn paused_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().expect("runtime")
}

/// A model of libavutil's `av_get_token`: leading whitespace skipped, `\`
/// takes the next character as is, `'...'` is taken as is (no escapes
/// inside), unescaped trailing whitespace dropped. Stops before a `term`
/// character; returns the token and the rest.
pub fn av_get_token<'a>(buf: &'a str, term: &[char]) -> (String, &'a str) {
    const WS: &[char] = &[' ', '\n', '\t', '\r'];
    let s = buf.trim_start_matches(WS);
    let mut out = String::new();
    let mut end = 0;
    let mut it = s.char_indices().peekable();
    let mut rest = "";
    let mut stopped = false;
    while let Some((i, c)) = it.next() {
        if term.contains(&c) {
            rest = &s[i..];
            stopped = true;
            break;
        }
        if c == '\\' {
            if let Some((_, n)) = it.next() {
                out.push(n);
            }
            end = out.len();
        } else if c == '\'' {
            for (_, n) in it.by_ref() {
                if n == '\'' {
                    break;
                }
                out.push(n);
            }
            end = out.len();
        } else {
            out.push(c);
            if !WS.contains(&c) {
                end = out.len();
            }
        }
    }
    if !stopped {
        rest = "";
    }
    out.truncate(end);
    (out, rest)
}

/// `key=value:key=value` as libavutil's option parsers split it.
fn options(mut s: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    while !s.is_empty() {
        let (k, r) = av_get_token(s, &['=', ':']);
        let r = r.strip_prefix('=').unwrap_or(r);
        let (v, r) = av_get_token(r, &[':']);
        out.push((k, v));
        s = r.strip_prefix(':').unwrap_or(r);
    }
    out
}

/// A filter chain as libavfilter's graph parser splits it: name, then
/// options up to `[ ] , ;`; filters separated by `,`. `None` when the text
/// holds anything but a plain chain.
pub fn parse_chain(mut s: &str) -> Option<Vec<(String, Vec<(String, String)>)>> {
    let mut out = vec![];
    loop {
        let (name, r) = av_get_token(s, &['=', ',', ';', '[']);
        let (opts, r) = match r.strip_prefix('=') {
            Some(r) => av_get_token(r, &['[', ']', ',', ';']),
            None => (String::new(), r),
        };
        out.push((name, options(&opts)));
        match r.chars().next() {
            None => return Some(out),
            Some(',') => s = &r[1..],
            Some(_) => return None,
        }
    }
}

/// A bitstream filter list as libavcodec splits it: `av_get_token(",")`
/// per filter, the name up to the first `=`, then the options.
pub fn parse_bsfs(mut s: &str) -> Vec<(String, Vec<(String, String)>)> {
    let mut out = vec![];
    loop {
        let (one, r) = av_get_token(s, &[',']);
        let (name, opts) = one.split_once('=').unwrap_or((&one, ""));
        out.push((name.to_string(), options(opts)));
        match r.strip_prefix(',') {
            Some(r) if !r.is_empty() => s = r,
            _ => return out,
        }
    }
}
