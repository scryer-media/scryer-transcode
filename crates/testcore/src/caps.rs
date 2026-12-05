//! What the tests need from the two ffmpeg binaries. Shared with the build
//! script, which reads the binaries once so a test that needs something a
//! binary lacks is reported as ignored instead of passing without running.

/// Video encoders a pass may be composed with, in order of preference.
pub const VIDEO_ENCODERS: &[&str] = &["libx265", "libsvtav1", "hevc_videotoolbox", "hevc_nvenc", "av1_nvenc"];

/// Encoder names from `ffmpeg -encoders`.
pub fn encoder_names(listing: &str) -> Vec<String> {
    listing.lines().skip_while(|l| !l.trim_start().starts_with("------")).skip(1).filter_map(|l| l.split_whitespace().nth(1).map(str::to_string)).collect()
}
