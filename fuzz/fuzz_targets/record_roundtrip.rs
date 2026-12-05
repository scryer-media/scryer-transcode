//! Records sealed by one side open on the other, byte for byte. A changed
//! bit, a dropped, repeated or swapped record, or a cut inside a record
//! fails authentication; a cut at a record boundary reads as a clean end of
//! a prefix, which the layers above must catch (h2 framing, upload sizes and
//! CRCs).
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_fuzz::{Wire, runtime};
use scryer_transcode_link::record::{Direction, SecureStream, TAG};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Default)]
struct Sink(Vec<u8>);
impl tokio::io::AsyncWrite for Sink {
    fn poll_write(mut self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>, b: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        self.0.extend_from_slice(b);
        std::task::Poll::Ready(Ok(b.len()))
    }
    fn poll_flush(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}
impl tokio::io::AsyncRead for Sink {
    fn poll_read(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>, _: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// The byte ranges of the records on the wire.
fn records(wire: &[u8]) -> Vec<std::ops::Range<usize>> {
    let mut out = vec![];
    let mut at = 0;
    while at + 4 <= wire.len() {
        let len = u32::from_be_bytes(wire[at..at + 4].try_into().unwrap()) as usize;
        out.push(at..at + 4 + len);
        at += 4 + len;
    }
    assert_eq!(at, wire.len(), "the sender wrote whole records");
    out
}

/// Plaintext bytes carried by `recs`.
fn carried(recs: &[std::ops::Range<usize>]) -> usize {
    recs.iter().map(|r| r.len() - 4 - TAG).sum()
}

fuzz_target!(|data: &[u8]| {
    // [change][where u16][chunk size][read step] then the plaintext.
    if data.len() < 5 {
        return;
    }
    let at = u16::from_be_bytes([data[1], data[2]]) as usize;
    let chunk = 1 + data[3] as usize * 97;
    let step = 1 + data[4] as usize;
    let plain = &data[5..];
    let rt = runtime();
    let mut tx = SecureStream::new(Sink::default(), [3; 32], Direction::WorkerToCore, [4; 32]);
    rt.block_on(async {
        for c in plain.chunks(chunk) {
            tx.write_all(c).await.unwrap();
        }
        tx.flush().await.unwrap();
    });
    let wire = tx.into_inner().0;
    let recs = records(&wire);
    let n = recs.len();
    // `Some(k)`: the read must end cleanly with the first k bytes;
    // `None`: it must fail.
    let (sent, expect): (Vec<u8>, Option<usize>) = match data[0] % 6 {
        // A changed bit.
        1 if at < wire.len() * 8 => {
            let mut w = wire.clone();
            w[at / 8] ^= 1 << (at % 8);
            (w, None)
        }
        // A dropped record; dropping the last one is a cut at a boundary.
        2 if at < n => {
            let mut w = wire.clone();
            w.drain(recs[at].clone());
            (w, (at + 1 == n).then(|| carried(&recs[..at])))
        }
        // A repeated record.
        3 if at < n => {
            let mut w = wire.clone();
            w.splice(recs[at].end..recs[at].end, wire[recs[at].clone()].to_vec());
            (w, None)
        }
        // Two records swapped.
        4 if at + 1 < n => {
            let mut w = wire[..recs[at].start].to_vec();
            w.extend_from_slice(&wire[recs[at + 1].clone()]);
            w.extend_from_slice(&wire[recs[at].clone()]);
            w.extend_from_slice(&wire[recs[at + 1].end..]);
            (w, None)
        }
        // A cut.
        5 if at < wire.len() => {
            let whole = recs.iter().take_while(|r| r.end <= at).count();
            let boundary = at == 0 || recs.iter().any(|r| r.end == at);
            (wire[..at].to_vec(), boundary.then(|| carried(&recs[..whole])))
        }
        _ => (wire.clone(), Some(plain.len())),
    };
    let mut rx = SecureStream::new(Wire { data: &sent, step }, [4; 32], Direction::CoreToWorker, [3; 32]);
    let mut out = Vec::new();
    let r = rt.block_on(rx.read_to_end(&mut out));
    match expect {
        None => assert!(r.is_err(), "a changed, dropped, repeated or swapped record went unnoticed"),
        Some(k) => {
            r.unwrap();
            assert_eq!(out, plain[..k]);
        }
    }
});
