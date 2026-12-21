//! What the tests need from the two ffmpeg binaries. Shared with the build
//! script, which reads the binaries once so a test that needs something a
//! binary lacks is reported as ignored instead of passing without running.

/// Video encoders a pass may be composed with, in order of preference.
pub const VIDEO_ENCODERS: &[&str] = &["libx265", "libsvtav1", "hevc_videotoolbox", "hevc_nvenc", "av1_nvenc"];

/// Filter names from `ffmpeg -filters`: rows whose third column is the
/// pads (`V->V`).
pub fn filter_names(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let (_, name, pads) = (w.next()?, w.next()?, w.next()?);
            pads.contains("->").then(|| name.to_string())
        })
        .collect()
}

/// Encoder names from `ffmpeg -encoders`.
pub fn encoder_names(listing: &str) -> Vec<String> {
    listing.lines().skip_while(|l| !l.trim_start().starts_with("------")).skip(1).filter_map(|l| l.split_whitespace().nth(1).map(str::to_string)).collect()
}

/// Muxer names from `ffmpeg -muxers`: the rows after the `--` line.
pub fn muxer_names(listing: &str) -> Vec<String> {
    listing.lines().skip_while(|l| l.trim() != "--").skip(1).filter_map(|l| l.split_whitespace().nth(1).map(str::to_string)).collect()
}
