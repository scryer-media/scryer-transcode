//! h2 body helpers both sides use.

use bytes::{Bytes, BytesMut};

use crate::error::{ErrorKind, LinkError};

/// Send `data` on an h2 stream, waiting for flow-control capacity.
pub async fn send_all(stream: &mut h2::SendStream<Bytes>, mut data: Bytes, end: bool) -> Result<(), LinkError> {
    if data.is_empty() {
        stream.send_data(Bytes::new(), end)?;
        return Ok(());
    }
    while !data.is_empty() {
        stream.reserve_capacity(data.len());
        let cap = match std::future::poll_fn(|cx| stream.poll_capacity(cx)).await {
            Some(c) => c?,
            None => return Err(LinkError::new(ErrorKind::Stream, "h2 stream closed")),
        };
        if cap == 0 {
            continue;
        }
        let chunk = data.split_to(cap.min(data.len()));
        stream.send_data(chunk, end && data.is_empty())?;
    }
    Ok(())
}

/// Read a whole h2 body, refusing more than `max` bytes. Flow-control
/// capacity is released as data arrives.
pub async fn read_body(body: &mut h2::RecvStream, max: usize) -> Result<Bytes, LinkError> {
    let mut out = BytesMut::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk?;
        let _ = body.flow_control().release_capacity(chunk.len());
        if out.len() + chunk.len() > max {
            return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("body larger than {max} bytes")));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out.freeze())
}
