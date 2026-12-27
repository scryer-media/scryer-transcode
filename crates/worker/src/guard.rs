//! Turns a pass into this worker's ffmpeg command line before anything is
//! fetched or run.
//!
//! The core sends a typed [`PassSpec`]; the translator in
//! `scryer_transcode_command` writes every argument in the spelling of
//! this worker's ffmpeg release and OS. A pass is refused, with a code, only
//! where it cannot run here as meant: the translator cannot write it for
//! this dialect, it names a device this worker did not prove, or it encodes
//! video in software on a hardware-only worker. The segment names ffmpeg
//! lists are checked as plain names in the run's folder before the worker
//! opens them.

pub use scryer_transcode_command::translate::{check_scratch_name, is_windows_device};
pub use scryer_transcode_command::{Command, CompareCommands, Dialect, PassContext, PassSpec, Refusal, codes};

/// The pass as this worker's ffmpeg runs it, or why it cannot run here.
pub fn resolve_pass(spec: &PassSpec, dialect: &Dialect, ctx: &PassContext, hardware_only: bool) -> Result<Command, Refusal> {
    if hardware_only && let Some(v) = spec.video.as_ref().filter(|v| v.encoder.is_software()) {
        return Err(Refusal::new(codes::HARDWARE_ONLY, format!("hardware-only worker; the pass encodes video in software ({:?})", v.encoder)));
    }
    scryer_transcode_command::translate(spec, dialect, ctx)
}

/// [`resolve_pass`] for a comparison: its two commands, the copy written
/// to `copied`. `muxers` is the ffmpeg's muxer listing when it was read;
/// both files are MP4, so a build that lists no `mp4` muxer is refused.
pub fn resolve_compare(
    spec: &PassSpec,
    dialect: &Dialect,
    ctx: &PassContext,
    copied: &str,
    muxers: Option<&[String]>,
    bitstream_filters: Option<&[String]>,
    hardware_only: bool,
) -> Result<CompareCommands, Refusal> {
    if hardware_only && let Some(v) = spec.video.as_ref().filter(|v| v.encoder.is_software()) {
        return Err(Refusal::new(codes::HARDWARE_ONLY, format!("hardware-only worker; the comparison encodes video in software ({:?})", v.encoder)));
    }
    if muxers.is_some_and(|m| !m.iter().any(|n| n == "mp4")) {
        return Err(Refusal::new(codes::MUXER, "this ffmpeg has no mp4 muxer, which a comparison writes"));
    }
    scryer_transcode_command::translate_compare(spec, dialect, ctx, copied, bitstream_filters)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use scryer_transcode_command::*;

    use super::*;

    const URL: &str = "http://127.0.0.1:41234/s/3f9a0c";

    fn devices() -> HashMap<String, String> {
        HashMap::from([("gpu0".to_string(), "/dev/dri/renderD128".to_string())])
    }

    fn dialect() -> Dialect {
        Dialect::for_build(Some(FFMPEG_FLOOR), Os::Linux).unwrap()
    }

    fn spec(encoder: VideoEncoder, decode: Decode) -> PassSpec {
        PassSpec {
            threads: None,
            source: Some(Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None, video_codec: None }),
            disc_read: None,
            title_read: None,
            range_read: None,
            stills: None,
            preview_clip: None,
            menu_text: None,
            video: Some(VideoEncode {
                encoder,
                stream: None,
                stream_id: None,
                decode,
                rate: None,
                cap: None,
                preset: None,
                tune: None,
                film_grain: None,
                tuning: None,
                key_interval: None,
                colour: None,
                hdr: None,
                bit_depth: BitDepth::Source,
                trim_us: None,
                key_frames_us: vec![],
                cuts_us: vec![],
                first_segment: 0,
                cut_every_us: None,
                crop_even: false,
                scale: None,
                tonemap: None,
                dolby_vision_dual_layer: false,
                fields: None,
                dolby_vision: false,
                expert: None,
            }),
            tracks: vec![SideTrack::Copy {
                stream: 1,
                stream_id: None,
                drop_before: None,
                subtitle: None,
                title: Default::default(),
                default: Default::default(),
            }],
            attachments: false,
            covers: false,
            kind: Default::default(),
            audio_arguments: Vec::new(),
            length_us: None,
            compare: None,
        }
    }

    fn resolve(s: &PassSpec, url: &str, hardware_only: bool) -> Result<Command, Refusal> {
        let d = devices();
        resolve_pass(
            s,
            &dialect(),
            &PassContext {
                input: scryer_transcode_command::Input::Link(url),
                devices: &d,
                filters: scryer_transcode_command::Filters::Unknown,
                decoders: Default::default(),
                encoders: Default::default(),
                fork: None,
            },
            hardware_only,
        )
    }

    fn hw(device: &str) -> Decode {
        Decode::Hardware { device: Some(device.into()) }
    }

    #[test]
    fn a_pass_resolves_and_logs_without_the_url_or_device_path() {
        let c = resolve(&spec(VideoEncoder::HevcVaapi, hw("gpu0")), URL, false).unwrap();
        assert_eq!(&c.argv[..2], ["-nostdin", "-n"]);
        let i = c.argv.iter().position(|a| a == "-i").unwrap();
        assert_eq!(&c.argv[i - 2..i], ["-protocol_whitelist", "http,tcp"]);
        assert_eq!((c.argv[i + 1].as_str(), c.shown[i + 1].as_str()), (URL, "<source>"));
        assert!(!c.shown.iter().any(|a| a.contains("127.0.0.1") || a.contains("/dev/")));
        assert!(c.argv.contains(&"/dev/dri/renderD128".to_string()) && c.shown.contains(&"gpu0".to_string()));
        assert_eq!(c.argv.last().unwrap(), "pipe:1");
        assert!(c.stdout);
        assert_eq!(c.segment_list, Some("v.csv"));
    }

    /// A device id resolves through this worker's probe; one it does not
    /// know cannot be translated.
    #[test]
    fn hardware_devices_resolve_through_the_probe() {
        for v in ["gpu1", "/dev/dri/renderD128"] {
            assert_eq!(resolve(&spec(VideoEncoder::HevcVaapi, hw(v)), URL, false).unwrap_err().code, codes::DEVICE, "{v}");
        }
        // Hardware decode with a software encoder is a contradiction.
        assert_eq!(resolve(&spec(VideoEncoder::X265, hw("gpu0")), URL, false).unwrap_err().code, codes::ENCODER_PARAMS);
    }

    /// A hardware-only worker refuses every software video encoder and
    /// accepts hardware encoders and passes without video.
    #[test]
    fn hardware_only_refuses_software_video_encoders() {
        for e in VideoEncoder::ALL {
            let r = resolve(&spec(e, Decode::Software), URL, true);
            if e.is_software() {
                assert_eq!(r.unwrap_err().code, codes::HARDWARE_ONLY, "{e:?}");
            } else {
                assert!(r.is_ok(), "{e:?}: {r:?}");
            }
        }
        let mut copy = spec(VideoEncoder::X265, Decode::Software);
        copy.video = None;
        assert!(resolve(&copy, URL, true).is_ok());
        assert!(resolve(&spec(VideoEncoder::X265, Decode::Software), URL, false).is_ok());
    }

    /// Windows path forms are never scratch names.
    #[test]
    fn windows_locations_are_not_scratch_names() {
        let forms = [
            "C:\\x.mkv",
            "C:x.mkv",
            "c:/x.mkv",
            "\\\\host\\share\\x.mkv",
            "\\\\?\\C:\\x.mkv",
            "\\\\.\\NUL",
            "//host/share/x",
            "NUL",
            "CON",
            "COM1",
            "nul.mkv",
            "con.csv",
            "COM9.mkv",
            "LPT1",
            "aux",
            "conin$",
            "../v.csv",
            ".v.csv",
        ];
        for f in forms {
            assert_eq!(check_scratch_name(f).unwrap_err().code, codes::OUTPUT, "{f}");
        }
        assert!(check_scratch_name("con1.mkv").is_ok() && check_scratch_name("com10.mkv").is_ok());
        // A trailing dot is dropped by Windows; scratch names may not end in one.
        assert!(check_scratch_name("x.mkv.").is_err());
        assert!(check_scratch_name(SEGMENT_LIST).is_ok() && check_scratch_name(&SEGMENT_PATTERN.replace("%04d", "0000")).is_ok());
    }
}
