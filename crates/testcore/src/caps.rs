//! What the tests need from the two ffmpeg binaries. Shared with the build
//! script, which reads the binaries once so a test that needs something a
//! binary lacks is reported as ignored instead of passing without running.

use std::path::Path;
use std::process::Command;

use scryer_transcode_link::listings::{Output, Query, Read, read_encoders, read_filters, read_muxers};

/// Video encoders a pass may be composed with, in order of preference.
pub const VIDEO_ENCODERS: &[&str] = &["libx265", "libsvtav1", "hevc_videotoolbox", "hevc_nvenc", "av1_nvenc"];

/// One listing of an ffmpeg, read by the link crate's reader for it: the
/// tests see what a worker reports for the same binary, whatever its release
/// prints around the table.
pub fn listed<T>(ffmpeg: &Path, query: Query, read: impl FnOnce(Option<Output<'_>>) -> Read<T>) -> Read<T> {
    let out = Command::new(ffmpeg).args(query.args()).output().ok();
    read(out.as_ref().map(|o| Output { success: o.status.success(), stdout: &o.stdout }))
}

/// The encoders an ffmpeg lists, by name.
pub fn encoders(ffmpeg: &Path) -> Read<Vec<String>> {
    Ok(listed(ffmpeg, Query::Encoders, read_encoders)?.into_iter().map(|e| e.name).collect())
}

/// The filters an ffmpeg lists.
pub fn filters(ffmpeg: &Path) -> Read<Vec<String>> {
    listed(ffmpeg, Query::Filters, read_filters)
}

/// The muxers an ffmpeg lists.
pub fn muxers(ffmpeg: &Path) -> Read<Vec<String>> {
    listed(ffmpeg, Query::Muxers, read_muxers)
}

#[cfg(test)]
mod tests {
    use crate::fixture::ffmpeg_under_test;

    /// The cfgs a test's `ignore` condition names say what the ffmpeg under
    /// test lists, as the worker reads it. Every ffmpeg a worker accepts
    /// lists the encoder, filter and muxer named first of each kind.
    #[test]
    #[cfg_attr(not(under_test_floor), ignore = "needs an ffmpeg under test at the worker's floor")]
    fn the_gates_say_what_the_ffmpeg_under_test_lists() {
        let bin = ffmpeg_under_test().unwrap();
        let (encoders, filters, muxers) = (super::encoders(&bin).unwrap(), super::filters(&bin).unwrap(), super::muxers(&bin).unwrap());
        for (gate, listed, name) in [
            (cfg!(under_test_has = "aac"), &encoders, "aac"),
            (cfg!(under_test_has = "libaom-av1"), &encoders, "libaom-av1"),
            (cfg!(under_test_filter = "scale"), &filters, "scale"),
            (cfg!(under_test_filter = "zscale"), &filters, "zscale"),
            (cfg!(under_test_muxer = "matroska"), &muxers, "matroska"),
            (cfg!(under_test_muxer = "image2"), &muxers, "image2"),
            (cfg!(under_test_muxer = "avif"), &muxers, "avif"),
        ] {
            assert_eq!(gate, listed.iter().any(|n| n == name), "{name}");
        }
        assert!(cfg!(all(under_test_has = "aac", under_test_filter = "scale", under_test_muxer = "matroska")));
    }
}
