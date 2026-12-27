//! The places a Blu-ray's clip can be read from, as its information file
//! gives them: no input panics, and what comes is bounded and in the clip.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_optical::access_points::{MAX_POINTS, access_points};

const PACKETS: u64 = 1 << 20;

fuzz_target!(|data: &[u8]| {
    if let Some(points) = access_points(data, PACKETS) {
        assert!(points.len() <= MAX_POINTS);
        assert!(points.iter().all(|point| u64::from(point.packet) < PACKETS));
    }
});
