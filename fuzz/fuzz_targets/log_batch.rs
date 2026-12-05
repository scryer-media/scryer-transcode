//! Log batches, through the accepting side's intake.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::log::{Batch, LogIntake};

fuzz_target!(|data: &[u8]| {
    let decoded = Batch::decode(data);
    if let Ok(b) = &decoded {
        assert_eq!(&Batch::decode(&b.encode().unwrap()).unwrap(), b);
    }
    // The intake admits exactly what decodes, charges what it admits and
    // gives it back on release.
    let intake = LogIntake::new(u64::MAX);
    match intake.accept("w", data, std::time::Instant::now(), 0) {
        Ok(a) => {
            let b = decoded.expect("the intake admitted a batch that does not decode");
            assert_eq!(a.records.len(), b.records.len());
            assert_eq!(intake.stored("w"), a.bytes);
            intake.released("w", a.bytes);
            assert_eq!(intake.stored("w"), 0);
        }
        Err(_) => assert_eq!(intake.stored("w"), 0),
    }
});
