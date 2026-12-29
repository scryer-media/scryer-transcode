//! The link inside a WebSocket: how it reaches the core through the web
//! address, port and proxy the core's web app is served on.
//!
//! The worker opens a WebSocket (RFC 6455) to [`LINK_PATH`] under the core's
//! web address and offers one subprotocol, [`SUBPROTOCOL`]. The request
//! carries no credential: the link's own handshake proves both ends, as on a
//! TCP connection, and all a proxy sees after the upgrade is ciphertext.
//!
//! From then on the link's bytes travel as binary messages in both
//! directions. The stream is their payloads one after the other; where one
//! message ends says nothing. A text message is a protocol error. A close
//! frame, or a connection that just ends, ends the stream like a closed TCP
//! connection. Pings are answered and otherwise ignored: the link's own
//! heartbeat says whether the peer is alive.
//!
//! [`Carrier`] makes the byte stream out of any [`MessageSocket`]. The worker
//! gets one from [`open`]. A core whose web server hands it a socket of
//! another type implements the trait for it.
//!
//! What a carrier holds is bounded and there is no queue: one received
//! message of at most [`MAX_MESSAGE`] bytes, and one message being sent of
//! at most [`SENT_MESSAGE`]. It reads no further message until the last is
//! taken, and takes no further bytes until the last message has left, so a
//! peer that stops reading stops the writer.

use std::error::Error as StdError;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, ready};

use bytes::{Bytes, BytesMut};
use futures_util::{Sink, Stream};
use http::{HeaderValue, Request, header};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

pub use crate::enrol::LINK_PATH;
use crate::enrol::WebAddress;
use crate::error::{ErrorKind, LinkError};
use crate::record::{MAX_RECORD, TAG};

/// The one subprotocol the worker offers and the core accepts.
pub const SUBPROTOCOL: &str = "scryer-transcode-link.v1";
/// Largest message sent: one full record of the link, its length and tag
/// included, so a record is never split over two.
pub const SENT_MESSAGE: usize = 4 + MAX_RECORD + TAG;
/// Largest message, and largest frame of one, accepted. Room for a peer or a
/// later version that sends several records at once.
pub const MAX_MESSAGE: usize = 1 << 20;
/// The WebSocket library's read buffer.
pub const READ_BUFFER: usize = 64 * 1024;
/// Bytes the library may gather before it writes: none, a message goes out
/// as it is given.
pub const WRITE_BUFFER: usize = 0;
/// Most bytes the library may hold unsent. A carrier hands over a message
/// only when the last has left, so this is never reached; it is room for one
/// with its frame header and an answer to a ping.
pub const MAX_WRITE_BUFFER: usize = 2 * SENT_MESSAGE;
/// Messages without data (pings, empty ones) taken in one poll before the
/// task lets others run.
const IDLE_MESSAGES: usize = 32;

/// The bounds above as the WebSocket library takes them.
pub fn config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(READ_BUFFER)
        .write_buffer_size(WRITE_BUFFER)
        .max_write_buffer_size(MAX_WRITE_BUFFER)
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
}

/// One message from the peer, as far as the link tells them apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    Binary(Bytes),
    /// Never sent by a peer that speaks the link.
    Text,
    /// A ping or a pong. The socket itself answers a ping.
    Control,
    Close,
}

/// How a carrier's connection ended.
#[derive(Debug, Clone)]
pub enum Ended {
    /// Closed by the peer or by this end, with a close frame or without.
    Closed,
    Fault(LinkError),
}

impl From<WsError> for Ended {
    fn from(e: WsError) -> Self {
        let fault = |kind, e: &dyn std::fmt::Display| Self::Fault(LinkError::new(kind, e.to_string()));
        match e {
            WsError::ConnectionClosed | WsError::AlreadyClosed => Self::Closed,
            WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake | ProtocolError::SendAfterClosing) => Self::Closed,
            WsError::Io(e) => Self::Fault(e.into()),
            WsError::Protocol(e) => fault(ErrorKind::Protocol, &e),
            WsError::Capacity(e) => fault(ErrorKind::Protocol, &e),
            // The text itself is not repeated.
            WsError::Utf8(_) => fault(ErrorKind::Protocol, &"a text message that is not UTF-8"),
            // None of these comes from a socket that is already open.
            e @ (WsError::Tls(_) | WsError::WriteBufferFull(_) | WsError::AttackAttempt | WsError::Url(_) | WsError::Http(_) | WsError::HttpFormat(_)) => {
                fault(ErrorKind::Protocol, &e)
            }
        }
    }
}

impl From<Box<dyn StdError + Send + Sync>> for Ended {
    /// For a web server whose socket hides the WebSocket library's error in a
    /// box. An error of another library, or of another version of this one,
    /// is a transport failure.
    fn from(e: Box<dyn StdError + Send + Sync>) -> Self {
        match e.downcast::<WsError>() {
            Ok(e) => (*e).into(),
            Err(e) => Self::Fault(LinkError::new(ErrorKind::Io, e.to_string())),
        }
    }
}

/// An open WebSocket, whichever library or web server holds it.
///
/// The three sending calls have the contract of [`futures_util::Sink`]:
/// `start_send` only after `poll_ready` said yes, which it does once the
/// message before has left.
pub trait MessageSocket {
    /// The next message; `None` once there are no more.
    fn poll_message(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Incoming, Ended>>>;
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Ended>>;
    /// Send `bytes` as one binary message.
    fn start_send(&mut self, bytes: Bytes) -> Result<(), Ended>;
    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Ended>>;
    /// Send a close frame, or finish answering one.
    fn poll_close(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Ended>>;
}

impl<S: AsyncRead + AsyncWrite + Unpin> MessageSocket for WebSocketStream<S> {
    fn poll_message(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Incoming, Ended>>> {
        Poll::Ready(ready!(Pin::new(self).poll_next(cx)).map(|r| match r {
            Ok(Message::Binary(bytes)) => Ok(Incoming::Binary(bytes)),
            Ok(Message::Text(_)) => Ok(Incoming::Text),
            Ok(Message::Close(_)) => Ok(Incoming::Close),
            // The library yields no raw frame when reading.
            Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => Ok(Incoming::Control),
            Err(e) => Err(e.into()),
        }))
    }

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Ended>> {
        Sink::poll_ready(Pin::new(self), cx).map_err(Into::into)
    }

    fn start_send(&mut self, bytes: Bytes) -> Result<(), Ended> {
        Sink::start_send(Pin::new(self), Message::Binary(bytes)).map_err(Into::into)
    }

    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Ended>> {
        Sink::poll_flush(Pin::new(self), cx).map_err(Into::into)
    }

    fn poll_close(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Ended>> {
        Sink::poll_close(Pin::new(self), cx).map_err(Into::into)
    }
}

/// Says how a carrier ended, also after the connection above has taken it:
/// HTTP/2 passes on that its transport failed, but not the coded cause.
#[derive(Debug, Clone, Default)]
pub struct CarrierEnd(Arc<OnceLock<Ended>>);

impl CarrierEnd {
    /// The first cause; `None` while the carrier is open, or when this end
    /// just dropped it.
    pub fn get(&self) -> Option<&Ended> {
        self.0.get()
    }

    /// The coded fault it ended with, if it was one.
    pub fn fault(&self) -> Option<&LinkError> {
        match self.0.get()? {
            Ended::Closed => None,
            Ended::Fault(e) => Some(e),
        }
    }
}

/// The link's byte stream over a WebSocket. Reading and writing belong to
/// one task, as the record layer over it has it.
///
/// A fault comes out as an [`io::Error`] that holds the [`LinkError`];
/// `LinkError::from` gets it back.
pub struct Carrier<W> {
    socket: W,
    /// What is left of the last message received.
    incoming: Bytes,
    /// Where a message to send is put together; its memory is used again once
    /// the message has left.
    outgoing: BytesMut,
    end: CarrierEnd,
}

impl<W: MessageSocket> Carrier<W> {
    pub fn new(socket: W) -> Self {
        Self { socket, incoming: Bytes::new(), outgoing: BytesMut::new(), end: CarrierEnd::default() }
    }

    /// Take before the carrier goes to the handshake.
    pub fn end(&self) -> CarrierEnd {
        self.end.clone()
    }

    /// Hand over what is left of the last message, if anything is.
    fn give(&mut self, buf: &mut ReadBuf<'_>) -> bool {
        let n = self.incoming.len().min(buf.remaining());
        if n == 0 {
            return false;
        }
        buf.put_slice(&self.incoming.split_to(n));
        if self.incoming.is_empty() {
            // The message's memory goes back now, not with the next.
            self.incoming = Bytes::new();
        }
        true
    }

    fn ended(&self, how: Ended) -> &Ended {
        self.end.0.get_or_init(|| how)
    }

    /// For a reader: a close is the end of the stream.
    fn stop_reading(&self, how: Ended) -> io::Result<()> {
        match self.ended(how) {
            Ended::Closed => Ok(()),
            Ended::Fault(e) => Err(as_io(e)),
        }
    }

    /// For a writer: a close is a broken pipe.
    fn stop_writing(&self, how: Ended) -> io::Error {
        match self.ended(how) {
            Ended::Closed => io::ErrorKind::BrokenPipe.into(),
            Ended::Fault(e) => as_io(e),
        }
    }

    fn fault(&self, detail: &str) -> io::Result<()> {
        self.stop_reading(Ended::Fault(LinkError::new(ErrorKind::Protocol, detail)))
    }
}

fn as_io(e: &LinkError) -> io::Error {
    let kind = if e.kind() == ErrorKind::Protocol { io::ErrorKind::InvalidData } else { io::ErrorKind::Other };
    io::Error::new(kind, e.clone())
}

impl<W: MessageSocket + Unpin> AsyncRead for Carrier<W> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        for _ in 0..IDLE_MESSAGES {
            if me.give(buf) {
                return Poll::Ready(Ok(()));
            }
            if let Some(how) = me.end.get() {
                return Poll::Ready(me.stop_reading(how.clone()));
            }
            match ready!(me.socket.poll_message(cx)) {
                Some(Ok(Incoming::Binary(bytes))) if bytes.len() > MAX_MESSAGE => return Poll::Ready(me.fault("a message larger than the link accepts")),
                // An empty one is not the end of the stream.
                Some(Ok(Incoming::Binary(bytes))) => me.incoming = bytes,
                Some(Ok(Incoming::Control)) => {}
                Some(Ok(Incoming::Text)) => return Poll::Ready(me.fault("a text message")),
                Some(Ok(Incoming::Close)) => {
                    // Lets the answering close frame leave if there is room;
                    // the stream ends either way.
                    let _ = me.socket.poll_flush(cx);
                    return Poll::Ready(me.stop_reading(Ended::Closed));
                }
                None => return Poll::Ready(me.stop_reading(Ended::Closed)),
                Some(Err(how)) => return Poll::Ready(me.stop_reading(how)),
            }
        }
        if me.give(buf) {
            return Poll::Ready(Ok(()));
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl<W: MessageSocket + Unpin> AsyncWrite for Carrier<W> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if let Some(how) = me.end.get() {
            return Poll::Ready(Err(me.stop_writing(how.clone())));
        }
        if let Err(how) = ready!(me.socket.poll_ready(cx)) {
            return Poll::Ready(Err(me.stop_writing(how)));
        }
        let n = data.len().min(SENT_MESSAGE);
        me.outgoing.extend_from_slice(&data[..n]);
        let message = me.outgoing.split().freeze();
        Poll::Ready(me.socket.start_send(message).map(|()| n).map_err(|how| me.stop_writing(how)))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        if let Some(how) = me.end.get() {
            return Poll::Ready(Err(me.stop_writing(how.clone())));
        }
        Poll::Ready(ready!(me.socket.poll_flush(cx)).map_err(|how| me.stop_writing(how)))
    }

    /// Sends the close frame. An end that already came is no failure to end.
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        if me.end.fault().is_some() {
            return Poll::Ready(Ok(()));
        }
        Poll::Ready(match ready!(me.socket.poll_close(cx)) {
            Ok(()) | Err(Ended::Closed) => Ok(()),
            Err(Ended::Fault(e)) => Err(as_io(&e)),
        })
    }
}

/// Worker side: ask for the link at the web address `to` on the connection
/// `io`, already secured when the address is `https`. The caller bounds the
/// time. An answer that is no upgrade (a redirect too: none is followed) is
/// [`ErrorKind::UpgradeRefused`], one without the link's subprotocol
/// [`ErrorKind::Subprotocol`].
pub async fn open<S: AsyncRead + AsyncWrite + Unpin>(io: S, to: &WebAddress) -> Result<Carrier<WebSocketStream<S>>, LinkError> {
    let request = Request::get(to.link_url())
        .header(header::HOST, to.authority())
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, generate_key())
        .header(header::SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(SUBPROTOCOL))
        .body(())
        .map_err(|_| LinkError::new(ErrorKind::UpgradeRefused, "no request can be made for this web address"))?;
    let (socket, _) = tokio_tungstenite::client_async_with_config(request, io, Some(config())).await.map_err(not_opened)?;
    Ok(Carrier::new(socket))
}

fn not_opened(e: WsError) -> LinkError {
    let refused = |e: &dyn std::fmt::Display| LinkError::new(ErrorKind::UpgradeRefused, e.to_string());
    match e {
        WsError::Http(answer) => LinkError::upgrade_refused(answer.status().as_u16()),
        WsError::Protocol(ProtocolError::SecWebSocketSubProtocolError(e)) => LinkError::new(ErrorKind::Subprotocol, e.to_string()),
        WsError::Io(e) => e.into(),
        WsError::ConnectionClosed | WsError::AlreadyClosed | WsError::Protocol(ProtocolError::HandshakeIncomplete) => {
            LinkError::new(ErrorKind::Io, "the connection ended before the web address answered")
        }
        WsError::Protocol(e) => refused(&e),
        WsError::Capacity(e) => refused(&e),
        // What the server sent is not repeated.
        WsError::Utf8(_) => refused(&"the answer holds a header that is not text"),
        e @ (WsError::Tls(_) | WsError::WriteBufferFull(_) | WsError::AttackAttempt | WsError::Url(_) | WsError::HttpFormat(_)) => refused(&e),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};
    use tokio_tungstenite::tungstenite::protocol::Role;

    use super::*;

    /// A failure bound only.
    const LIMIT: Duration = Duration::from_secs(60);

    async fn within<T>(f: impl Future<Output = T>) -> T {
        tokio::time::timeout(LIMIT, f).await.expect("in time")
    }

    /// A worker's carrier and the core's bare WebSocket, over a pipe that
    /// holds `room` bytes each way.
    async fn pair(room: usize) -> (Carrier<WebSocketStream<DuplexStream>>, WebSocketStream<DuplexStream>) {
        let (a, b) = duplex(room);
        let worker = WebSocketStream::from_raw_socket(a, Role::Client, Some(config())).await;
        (Carrier::new(worker), WebSocketStream::from_raw_socket(b, Role::Server, Some(config())).await)
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    fn kind(e: io::Error) -> ErrorKind {
        LinkError::from(e).kind()
    }

    #[tokio::test]
    async fn bytes_cross_in_order_whatever_the_messages() {
        let (worker, core) = pair(8 * 1024).await;
        let core = Carrier::new(core);
        let data = pattern(3 * SENT_MESSAGE + 17);
        let (mut from_core, mut to_core) = tokio::io::split(worker);
        let (mut from_worker, mut to_worker) = tokio::io::split(core);
        let send = async |to: &mut (dyn AsyncWrite + Unpin + Send)| {
            to.write_all(&data).await.unwrap();
            to.flush().await.unwrap();
        };
        let (mut up, mut down) = (vec![0; data.len()], vec![0; data.len()]);
        let all = async { tokio::join!(send(&mut to_core), send(&mut to_worker), from_worker.read_exact(&mut up), from_core.read_exact(&mut down)) };
        let (.., up_read, down_read) = within(all).await;
        up_read.unwrap();
        down_read.unwrap();
        assert!(up == data && down == data);
    }

    #[tokio::test]
    async fn message_boundaries_pings_and_empty_messages_mean_nothing() {
        let (mut worker, mut core) = pair(64 * 1024).await;
        for m in [
            Message::Binary(Bytes::from_static(b"ab")),
            Message::Binary(Bytes::new()),
            Message::Ping(Bytes::from_static(b"there?")),
            Message::Binary(Bytes::from_static(b"cde")),
        ] {
            core.send(m).await.unwrap();
        }
        let mut got = [0; 5];
        within(worker.read_exact(&mut got)).await.unwrap();
        assert_eq!(&got, b"abcde");
        worker.write_all(b"x").await.unwrap();
        worker.flush().await.unwrap();
        let answer = within(core.next()).await.unwrap().unwrap();
        assert_eq!(answer, Message::Pong(Bytes::from_static(b"there?")));
        assert_eq!(within(core.next()).await.unwrap().unwrap(), Message::Binary(Bytes::from_static(b"x")));
    }

    /// Far more messages without data than one poll takes: the reader lets
    /// others run, and still gets what comes after them.
    #[tokio::test]
    async fn a_run_of_pings_does_not_end_or_hold_the_stream() {
        let (mut worker, mut core) = pair(64 * 1024).await;
        for _ in 0..IDLE_MESSAGES * 3 {
            core.send(Message::Pong(Bytes::new())).await.unwrap();
        }
        core.send(Message::Binary(Bytes::from_static(b"on"))).await.unwrap();
        let mut got = [0; 2];
        within(worker.read_exact(&mut got)).await.unwrap();
        assert_eq!(&got, b"on");
    }

    #[tokio::test]
    async fn a_text_message_is_a_protocol_error_for_reader_and_writer() {
        let (mut worker, mut core) = pair(64 * 1024).await;
        let end = worker.end();
        core.send(Message::text("hello")).await.unwrap();
        assert!(end.get().is_none());
        assert_eq!(kind(within(worker.read_u8()).await.unwrap_err()), ErrorKind::Protocol);
        assert_eq!(kind(worker.write_all(b"x").await.unwrap_err()), ErrorKind::Protocol);
        assert_eq!(end.fault().map(LinkError::code), Some("LINK_PROTOCOL"));
    }

    #[tokio::test]
    async fn a_message_past_the_bound_is_refused() {
        let (a, b) = duplex(64 * 1024);
        let mut worker = Carrier::new(WebSocketStream::from_raw_socket(a, Role::Client, Some(config())).await);
        let mut core = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        let send = async {
            // The refusal can come before all of it is sent.
            let _ = core.send(Message::Binary(vec![0; MAX_MESSAGE + 1].into())).await;
        };
        let read = async move { worker.read_u8().await.unwrap_err() };
        let (e, ()) = within(async { tokio::join!(read, send) }).await;
        assert_eq!(kind(e), ErrorKind::Protocol);
    }

    #[tokio::test]
    async fn a_close_frame_or_a_lost_connection_ends_the_stream() {
        for with_frame in [true, false] {
            let (mut worker, mut core) = pair(64 * 1024).await;
            core.send(Message::Binary(Bytes::from_static(b"last"))).await.unwrap();
            if with_frame {
                core.send(Message::Close(None)).await.unwrap();
            } else {
                drop(core);
            }
            let mut got = Vec::new();
            within(worker.read_to_end(&mut got)).await.unwrap();
            assert_eq!(got, b"last", "{with_frame}");
            assert!(matches!(worker.end().get(), Some(Ended::Closed)));
            assert_eq!(worker.write_all(b"x").await.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
            // As the handshake and the record layer meet it.
            assert_eq!(kind(worker.read_u8().await.unwrap_err()), ErrorKind::Io);
        }
    }

    #[tokio::test]
    async fn shutting_down_sends_a_close_frame() {
        let (mut worker, mut core) = pair(64 * 1024).await;
        within(worker.shutdown()).await.unwrap();
        assert!(matches!(within(core.next()).await, Some(Ok(Message::Close(_)))));
    }

    /// A socket that counts what it was given and lets nothing leave until
    /// told.
    #[derive(Default)]
    struct Stuck {
        held: usize,
        given: usize,
    }

    impl MessageSocket for Stuck {
        fn poll_message(&mut self, _: &mut Context<'_>) -> Poll<Option<Result<Incoming, Ended>>> {
            Poll::Pending
        }

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Ended>> {
            if self.held == 0 { Poll::Ready(Ok(())) } else { Poll::Pending }
        }

        fn start_send(&mut self, bytes: Bytes) -> Result<(), Ended> {
            self.held += bytes.len();
            self.given += 1;
            Ok(())
        }

        fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Ended>> {
            self.poll_ready(cx)
        }

        fn poll_close(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Ended>> {
            self.poll_ready(cx)
        }
    }

    #[test]
    fn one_message_is_under_way_at_a_time() {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut c = Carrier::new(Stuck::default());
        let data = pattern(10 * SENT_MESSAGE);
        assert!(matches!(Pin::new(&mut c).poll_write(&mut cx, &data), Poll::Ready(Ok(SENT_MESSAGE))));
        for _ in 0..3 {
            assert!(Pin::new(&mut c).poll_write(&mut cx, &data).is_pending());
        }
        assert_eq!((c.socket.held, c.socket.given), (SENT_MESSAGE, 1));
        c.socket.held = 0;
        assert!(matches!(Pin::new(&mut c).poll_write(&mut cx, &data[..5]), Poll::Ready(Ok(5))));
        assert_eq!((c.socket.held, c.socket.given), (5, 2));
    }

    /// The same through the real WebSocket: with a peer that reads nothing the
    /// writer stops once the pipe is full and one message waits, and goes on
    /// when the peer reads.
    #[tokio::test]
    async fn a_peer_that_does_not_read_stops_the_writer() {
        const ROOM: usize = 16 * 1024;
        let (mut worker, core) = pair(ROOM).await;
        let data = pattern(64 * SENT_MESSAGE);
        let mut taken = 0;
        std::future::poll_fn(|cx| {
            while taken < data.len() {
                match Pin::new(&mut worker).poll_write(cx, &data[taken..]) {
                    Poll::Ready(n) => taken += n.unwrap(),
                    Poll::Pending => break,
                }
            }
            Poll::Ready(())
        })
        .await;
        assert_eq!(taken, SENT_MESSAGE, "the pipe has room for less than one message, so one is under way");
        let mut core = Carrier::new(core);
        let mut got = vec![0; data.len()];
        let write = async {
            worker.write_all(&data[taken..]).await.unwrap();
            worker.flush().await.unwrap();
        };
        within(async { tokio::join!(write, core.read_exact(&mut got)).1.unwrap() }).await;
        assert!(got == data);
    }

    /// What the web address answers instead of the link, each by its code.
    #[tokio::test]
    async fn an_address_that_does_not_open_the_link_is_told_apart() {
        let to: WebAddress = "http://core.test/base".parse().unwrap();
        for (answer, kind, status) in [
            ("HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n", ErrorKind::UpgradeRefused, Some(404)),
            ("HTTP/1.1 302 Found\r\nlocation: https://core.test/\r\n\r\n", ErrorKind::UpgradeRefused, Some(302)),
            ("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi", ErrorKind::UpgradeRefused, Some(200)),
            ("SSH-2.0-something\r\n\r\n", ErrorKind::UpgradeRefused, None),
            ("", ErrorKind::Io, None),
        ] {
            let (worker, mut core) = duplex(8 * 1024);
            let serve = async {
                let mut asked = Vec::new();
                while !asked.ends_with(b"\r\n\r\n") {
                    asked.push(core.read_u8().await.unwrap());
                }
                core.write_all(answer.as_bytes()).await.unwrap();
                drop(core);
                String::from_utf8(asked).unwrap().to_ascii_lowercase()
            };
            let (e, asked) = within(async { tokio::join!(open(worker, &to), serve) }).await;
            let e = e.err().expect("no link");
            assert_eq!((e.kind(), e.http_status()), (kind, status), "{answer:?}: {e}");
            assert!(asked.starts_with("get /base/transcode-link http/1.1\r\n"), "{asked}");
            assert!(asked.contains("host: core.test\r\n") && asked.contains("sec-websocket-protocol: scryer-transcode-link.v1\r\n"), "{asked}");
            assert!(!asked.contains("cookie") && !asked.contains("authorization"), "{asked}");
        }
    }

    #[tokio::test]
    async fn another_subprotocol_or_none_is_refused_by_the_worker() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let to: WebAddress = "http://core.test".parse().unwrap();
        for chosen in [None, Some("chat")] {
            let (worker, core) = duplex(8 * 1024);
            #[allow(clippy::result_large_err)]
            let choose = |_: &Request, mut r: Response| {
                if let Some(p) = chosen {
                    r.headers_mut().insert(header::SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(p));
                }
                Ok(r)
            };
            let (opened, _core) = within(async { tokio::join!(open(worker, &to), tokio_tungstenite::accept_hdr_async(core, choose)) }).await;
            assert_eq!(opened.err().expect("no link").kind(), ErrorKind::Subprotocol, "{chosen:?}");
        }
    }
}
