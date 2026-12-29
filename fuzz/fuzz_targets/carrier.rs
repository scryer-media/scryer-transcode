//! The carrier over any bytes a WebSocket peer sends, as the worker's end
//! after the upgrade and as the core's: it must never panic, hand out more
//! than arrived, or end with an error that has no code.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_fuzz::{Wire, runtime};
use scryer_transcode_link::LinkError;
use scryer_transcode_link::carrier::{Carrier, config};
use tokio::io::AsyncReadExt;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::Role;

fuzz_target!(|data: &[u8]| {
    let Some((head, data)) = data.split_first() else { return };
    let role = if head & 1 == 0 { Role::Client } else { Role::Server };
    let wire = Wire { data, step: (head >> 1) as usize + 1 };
    runtime().block_on(async {
        let mut c = Carrier::new(WebSocketStream::from_raw_socket(wire, role, Some(config())).await);
        let end = c.end();
        let mut out = Vec::new();
        let r = c.read_to_end(&mut out).await;
        assert!(out.len() <= data.len());
        assert!(end.get().is_some());
        if let Err(e) = r {
            assert_eq!(Some(LinkError::from(e).kind()), end.fault().map(LinkError::kind));
        }
    });
});
