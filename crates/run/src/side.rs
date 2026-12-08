//! The side stream: ffmpeg's standard output, a Matroska stream of the
//! streams that are not split into segments.

use std::io;
use std::sync::atomic::Ordering;

use scryer_transcode_link::attachments::AttachmentScan;
use scryer_transcode_link::pass::PassWatch;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;

/// What the side stream carried.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SideStats {
    pub bytes: u64,
    /// CRC64-NVMe of every byte written.
    pub crc64: u64,
    /// The attached files counted, when asked for and the stream was read
    /// whole.
    pub attachments: Option<u32>,
    /// The stream ended with an error rather than at its end, or there was
    /// none.
    pub cut_short: bool,
    /// Writing it failed; the rest was read and dropped.
    pub write_failed: Option<io::ErrorKind>,
}

/// Copy `stream` into `writer` byte for byte, with back-pressure, counting
/// each byte written in `watch` and, when `scan_attachments`, the attached
/// files it carries. A write that fails is reported once on `failed` and
/// the rest of the stream is read and dropped, so ffmpeg is never held back
/// by a writer that has given up. The writer is shut down at the end.
pub async fn copy_side<R, W>(
    stream: Option<R>,
    mut writer: W,
    scan_attachments: bool,
    watch: &PassWatch,
    failed: &watch::Sender<Option<io::ErrorKind>>,
) -> SideStats
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut stats = SideStats::default();
    let Some(mut stream) = stream else {
        stats.cut_short = true;
        return stats;
    };
    let mut crc = crc_turbo::Digest::new(crc_turbo::CrcAlgorithm::Crc64Nvme);
    let mut scan = scan_attachments.then(AttachmentScan::default);
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = match stream.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => {
                stats.cut_short = true;
                break;
            }
        };
        if stats.write_failed.is_some() {
            continue;
        }
        let chunk = &buffer[..read];
        if let Err(error) = writer.write_all(chunk).await {
            stats.write_failed = Some(error.kind());
            failed.send_replace(Some(error.kind()));
            continue;
        }
        crc.update(chunk);
        if let Some(scan) = scan.as_mut() {
            scan.feed(chunk);
        }
        stats.bytes = stats.bytes.saturating_add(read as u64);
        watch.side_bytes.fetch_add(read as u64, Ordering::Relaxed);
    }
    if stats.write_failed.is_none()
        && let Err(error) = writer.shutdown().await
    {
        stats.write_failed = Some(error.kind());
    }
    stats.crc64 = crc.finalize();
    stats.attachments = scan.as_ref().and_then(AttachmentScan::finish);
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    #[tokio::test]
    async fn every_byte_is_written_counted_and_checksummed() {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let (failed, rx) = watch::channel(None);
        let watch = PassWatch::default();
        let mut out = Vec::new();
        let stats = copy_side(Some(&data[..]), &mut out, false, &watch, &failed).await;
        assert_eq!(out, data);
        assert_eq!(stats.bytes, data.len() as u64);
        assert_eq!(stats.crc64, scryer_transcode_link::crc64(&data));
        assert_eq!((stats.cut_short, stats.write_failed, stats.attachments), (false, None, None));
        assert_eq!(watch.side_bytes.load(Ordering::Relaxed), data.len() as u64);
        assert_eq!(*rx.borrow(), None);
    }

    /// A writer that fails once is reported once; the stream is still read
    /// to its end and nothing more is written or counted.
    #[tokio::test]
    async fn a_failed_write_is_reported_and_the_rest_is_drained() {
        struct Broken(usize);
        impl AsyncWrite for Broken {
            fn poll_write(mut self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
                self.0 += 1;
                Poll::Ready(Err(io::Error::from(io::ErrorKind::StorageFull)))
            }
            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
        let data = vec![7u8; 300_000];
        let (failed, rx) = watch::channel(None);
        let watch = PassWatch::default();
        let mut writer = Broken(0);
        let mut reader = &data[..];
        let stats = copy_side(Some(&mut reader), &mut writer, false, &watch, &failed).await;
        assert_eq!(stats.write_failed, Some(io::ErrorKind::StorageFull));
        assert_eq!(stats.bytes, 0);
        assert_eq!(writer.0, 1, "one write is tried, then the stream is only read");
        assert!(reader.is_empty(), "the stream was read to its end");
        assert_eq!(*rx.borrow(), Some(io::ErrorKind::StorageFull));
    }

    #[tokio::test]
    async fn no_stream_is_a_cut_short_one() {
        let (failed, _rx) = watch::channel(None);
        let stats = copy_side(None::<&[u8]>, tokio::io::sink(), true, &PassWatch::default(), &failed).await;
        assert!(stats.cut_short);
        assert_eq!(stats.bytes, 0);
    }
}
