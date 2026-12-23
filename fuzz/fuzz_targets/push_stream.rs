//! The control stream split into pushes, whatever the chunking.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::ErrorKind;
use scryer_transcode_link::messages::{MAX_PUSH_ATTACHMENT, MAX_PUSH_JSON, PushReader, encode_push, validate_push};

fuzz_target!(|data: &[u8]| {
    let Some((&step, rest)) = data.split_first() else { return };
    let mut r = PushReader::default();
    for chunk in rest.chunks(step as usize + 1) {
        r.feed(chunk);
        assert!(r.buffered() <= MAX_PUSH_JSON + MAX_PUSH_ATTACHMENT + 8);
        loop {
            match r.next_push() {
                Ok(Some((p, att))) => {
                    // A push that parses is either refused alone by the
                    // receiver's check, typed, or encodes again and reads
                    // back the same.
                    if let Err(e) = validate_push(&p, &att) {
                        assert_eq!(e.kind(), ErrorKind::PushMalformed);
                        assert!(encode_push(&p, &att).is_err(), "the sender encoded a push the receiver refuses");
                        continue;
                    }
                    let bytes = match encode_push(&p, &att) {
                        Ok(b) => b,
                        // Fields left out on the wire are written out again,
                        // so a push at the bound can grow past it.
                        Err(e) if e.kind() == ErrorKind::PushJsonTooLarge => continue,
                        Err(e) => panic!("a valid push did not encode: {e:?}"),
                    };
                    let mut again = PushReader::default();
                    again.feed(&bytes);
                    let (q, att_again) = again.next_push().expect("an encoded push decodes").expect("an encoded push is whole");
                    assert_eq!(q, p);
                    assert_eq!(att_again, att);
                    assert_eq!(again.buffered(), 0);
                }
                Ok(None) => break,
                Err(_) => return,
            }
        }
    }
});
