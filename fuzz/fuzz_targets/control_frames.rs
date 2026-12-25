//! The worker's control channel split into frames and read as requests and
//! replies, whatever the chunking.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::control::{Frame, FrameReader, MAX_FRAME, Message, Request, decode_reply, decode_request, encode_reply, encode_request};

fuzz_target!(|data: &[u8]| {
    let Some((&step, rest)) = data.split_first() else { return };
    let mut reader = FrameReader::default();
    for mut chunk in rest.chunks(step as usize + 1) {
        while let Some(frame) = reader.next(&mut chunk) {
            let body = match frame {
                Frame::Body(body) => body,
                Frame::TooLarge(stated) => {
                    assert!(stated as usize > MAX_FRAME);
                    continue;
                }
            };
            assert!(body.len() <= MAX_FRAME);
            // What parses encodes and parses again, except what this build
            // does not know and never sends.
            if let Ok((id, request)) = decode_request(&body)
                && let Ok(frame) = encode_request(id, &request)
                && request != Request::Unknown
            {
                let again = decode_request(&frame[4..]).unwrap();
                assert_eq!(again.0, id);
                assert_eq!(again.1.kind(), request.kind());
            }
            if let Ok(reply) = decode_reply(&body)
                && reply.message != Message::Unknown
                && let Ok(frame) = encode_reply(&reply)
            {
                assert_eq!(decode_reply(&frame[4..]).unwrap().id, reply.id);
            }
        }
        assert!(chunk.is_empty() && reader.buffered() <= MAX_FRAME + 4);
    }
});
