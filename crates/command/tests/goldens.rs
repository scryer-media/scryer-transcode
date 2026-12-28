//! Each pass translated for every release line and OS. The literals under
//! `OLD_*` are the argv the string composer wrote for the same passes; the
//! translator writes them byte for byte, with the log level and progress report added.

use std::collections::HashMap;

use scryer_transcode_command::*;

const URL: &str = "http://127.0.0.1:41234/s/3f9a0c";
const DEVICE: &str = "/dev/dri/renderD128";
const RELEASES: [FfmpegRelease; 2] = [FfmpegRelease { major: 8, minor: 1 }, FfmpegRelease { major: 9, minor: 1 }];
const OSES: [Os; 3] = [Os::Linux, Os::Macos, Os::Windows];

fn devices() -> HashMap<String, String> {
    HashMap::from([("gpu0".to_string(), DEVICE.to_string())])
}

/// Every filter the translator writes: a build that lists them all.
const EVERY_FILTER: &[&str] = &[
    "trim",
    "crop",
    "scale",
    "format",
    "hwupload",
    "scale_vaapi",
    "vpp_qsv",
    "scale_cuda",
    "scale_d3d11",
    "setparams",
    "zscale",
    "tonemap",
    "sidedata",
    "asetpts",
    "atrim",
    "aresample",
    "aformat",
    "select",
    "tile",
    "bwdif",
    "fieldmatch",
    "yadif",
    "decimate",
    "settb",
    "setpts",
    "fps",
];

fn listing(without: &[&str]) -> Vec<String> {
    EVERY_FILTER.iter().filter(|f| !without.contains(f)).map(|f| f.to_string()).collect()
}

fn run(spec: &PassSpec, release: FfmpegRelease, os: Os) -> Result<Command, Refusal> {
    let all = listing(&[]);
    run_with(spec, release, os, Filters::Listed(&all))
}

fn run_with(spec: &PassSpec, release: FfmpegRelease, os: Os, filters: Filters) -> Result<Command, Refusal> {
    let d = devices();
    translate(
        spec,
        &Dialect::for_build(Some(release), os).unwrap(),
        &PassContext { input: Input::Link(URL), devices: &d, filters, decoders: Default::default(), encoders: Default::default(), fork: None },
    )
}

fn linux(spec: &PassSpec) -> Result<Command, Refusal> {
    run(spec, RELEASES[1], Os::Linux)
}

fn video(encoder: VideoEncoder) -> VideoEncode {
    VideoEncode {
        encoder,
        stream: None,
        stream_id: None,
        decode: Decode::Software,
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
    }
}

fn hw(device: Option<&str>) -> Decode {
    Decode::Hardware { device: device.map(str::to_string) }
}

fn copy(stream: u32, drop_before: Option<i64>) -> SideTrack {
    SideTrack::Copy { stream, stream_id: None, drop_before, subtitle: None, title: Default::default(), default: Default::default() }
}

const GRID: ResumeGrid = ResumeGrid { spacing: 1536, frame: 1536, key_offset: -256 };

fn pass(format: SourceFormat, seek_cs: u32, video: Option<VideoEncode>, tracks: Vec<SideTrack>) -> PassSpec {
    PassSpec {
        threads: None,
        source: Some(Source { format, seek_cs, probe: None, video_codec: None }),
        video,
        tracks,
        attachments: false,
        covers: false,
        kind: Default::default(),
        audio_arguments: Vec::new(),
        length_us: None,
        disc_read: None,
        title_read: None,
        range_read: None,
        stills: None,
        preview_clip: None,
        menu_text: None,
        compare: None,
    }
}

fn case(name: char) -> PassSpec {
    use VideoEncoder::*;
    match name {
        'a' => pass(
            SourceFormat::Matroska,
            0,
            Some(VideoEncode {
                rate: Some(RateControl::Crf { value: 30 }),
                preset: Some(Preset::X265 { speed: X265Speed::Veryfast }),
                key_frames_us: vec![2_000_003, 4_000_003, 6_000_003],
                cuts_us: vec![1_960_003, 3_960_003, 5_960_003],
                ..video(X265)
            }),
            vec![copy(1, None), copy(2, None), copy(3, None)],
        ),
        'b' => pass(
            SourceFormat::Mov,
            350,
            Some(VideoEncode {
                decode: hw(Some("gpu0")),
                rate: Some(RateControl::Bitrate { bits_per_second: 2_000_000 }),
                trim_us: Some(4_000_003),
                key_frames_us: vec![2_000_003, 4_000_003, 6_000_003, 8_000_003],
                cuts_us: vec![2_040_003, 4_040_003],
                first_segment: 2,
                cut_every_us: None,
                ..video(HevcVaapi)
            }),
            vec![
                copy(1, Some(3968)),
                SideTrack::Opus {
                    stream: 1,
                    channels: 2,
                    bits_per_second: 160_000,
                    resume: Some(GRID),
                    trim_samples: Some(67200),
                    preroll_packets: 50,
                    stream_id: None,
                    title: Default::default(),
                    default: Default::default(),
                },
                copy(3, Some(4000)),
            ],
        ),
        'c' => pass(
            SourceFormat::Mpegts,
            0,
            None,
            vec![
                copy(0, None),
                SideTrack::Opus {
                    stream: 1,
                    channels: 2,
                    bits_per_second: 160_000,
                    resume: None,
                    trim_samples: None,
                    preroll_packets: 0,
                    stream_id: None,
                    title: Default::default(),
                    default: Default::default(),
                },
                copy(2, None),
            ],
        ),
        'd' => pass(
            SourceFormat::Matroska,
            100,
            Some(VideoEncode {
                decode: hw(None),
                rate: Some(RateControl::Cq { value: 30 }),
                preset: Some(Preset::Nvenc { level: 4 }),
                trim_us: Some(2_000_003),
                key_frames_us: vec![2_000_003],
                first_segment: 1,
                cut_every_us: None,
                ..video(HevcNvenc)
            }),
            vec![copy(1, None)],
        ),
        'e' => pass(
            SourceFormat::Matroska,
            0,
            Some(VideoEncode { rate: Some(RateControl::Crf { value: 35 }), preset: Some(Preset::SvtAv1 { level: 10 }), ..video(SvtAv1) }),
            vec![],
        ),
        'f' => pass(
            SourceFormat::Matroska,
            0,
            Some(VideoEncode {
                decode: hw(Some("gpu0")),
                rate: Some(RateControl::Bitrate { bits_per_second: 4_000_000 }),
                key_frames_us: vec![1_500_000],
                cuts_us: vec![1_500_000],
                ..video(HevcQsv)
            }),
            vec![copy(1, None)],
        ),
        'g' => pass(
            SourceFormat::Matroska,
            0,
            Some(VideoEncode {
                decode: hw(None),
                rate: Some(RateControl::Bitrate { bits_per_second: 6_000_000 }),
                key_frames_us: vec![2_000_000],
                cuts_us: vec![2_000_000],
                ..video(HevcAmf)
            }),
            vec![copy(1, None)],
        ),
        'h' => pass(
            SourceFormat::Matroska,
            0,
            Some(VideoEncode {
                decode: hw(None),
                rate: Some(RateControl::Bitrate { bits_per_second: 2_000_000 }),
                key_frames_us: vec![2_000_003, 4_000_003],
                cuts_us: vec![2_000_003, 4_000_003],
                ..video(HevcVideotoolbox)
            }),
            vec![copy(1, None)],
        ),
        'i' => pass(
            SourceFormat::Matroska,
            40,
            None,
            vec![
                copy(0, Some(600)),
                SideTrack::Opus {
                    stream: 1,
                    channels: 2,
                    bits_per_second: 160_000,
                    resume: Some(GRID),
                    trim_samples: Some(0),
                    preroll_packets: 30,
                    stream_id: None,
                    title: Default::default(),
                    default: Default::default(),
                },
            ],
        ),
        _ => unreachable!(),
    }
}

const CASES: [char; 9] = ['a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i'];

const OLD_A: &[&str] = &[
    "-nostdin",
    "-n",
    "-copyts",
    "-noaccurate_seek",
    "-f",
    "matroska",
    "-protocol_whitelist",
    "http,tcp",
    "-i",
    "http://127.0.0.1:41234/s/3f9a0c",
    "-map",
    "0:V:0",
    "-an",
    "-sn",
    "-dn",
    "-fps_mode",
    "passthrough",
    "-c:v",
    "libx265",
    "-preset",
    "veryfast",
    "-crf",
    "30",
    "-force_key_frames",
    "2.000003,4.000003,6.000003",
    "-forced-idr",
    "1",
    "-avoid_negative_ts",
    "disabled",
    "-f",
    "segment",
    "-segment_times",
    "1.960003,3.960003,5.960003",
    "-segment_start_number",
    "0",
    "-segment_format",
    "matroska",
    "-segment_list",
    "v.csv",
    "-segment_list_type",
    "csv",
    "v%04d.mkv",
    "-map",
    "0:1",
    "-map",
    "0:2",
    "-map",
    "0:3",
    "-c:0",
    "copy",
    "-c:1",
    "copy",
    "-c:2",
    "copy",
    "-strict",
    "experimental",
    "-avoid_negative_ts",
    "disabled",
    "-max_interleave_delta",
    "10000000",
    "-f",
    "matroska",
    "pipe:1",
];
const OLD_B: &[&str] = &[
    "-nostdin",
    "-n",
    "-copyts",
    "-noaccurate_seek",
    "-ss",
    "3.50",
    "-hwaccel",
    "vaapi",
    "-hwaccel_device",
    "/dev/dri/renderD128",
    "-hwaccel_output_format",
    "vaapi",
    "-f",
    "mov",
    "-protocol_whitelist",
    "http,tcp",
    "-i",
    "http://127.0.0.1:41234/s/3f9a0c",
    "-map",
    "0:V:0",
    "-an",
    "-sn",
    "-dn",
    "-fps_mode",
    "passthrough",
    "-vf",
    "trim=start=4.000003",
    "-c:v",
    "hevc_vaapi",
    "-b:v",
    "2M",
    "-force_key_frames",
    "2.000003,4.000003,6.000003,8.000003",
    "-avoid_negative_ts",
    "disabled",
    "-f",
    "segment",
    "-segment_times",
    "2.040003,4.040003",
    "-segment_start_number",
    "2",
    "-segment_format",
    "matroska",
    "-segment_list",
    "v.csv",
    "-segment_list_type",
    "csv",
    "v%04d.mkv",
    "-map",
    "0:1",
    "-map",
    "0:1",
    "-map",
    "0:3",
    "-c:0",
    "copy",
    "-bsf:0",
    "noise=drop=if(eq(pts\\,nopts)\\,lt(dts\\,3968)\\,lt(pts\\,3968))",
    "-filter:1",
    "asetpts=expr=st(0\\,if(eq(N\\,0)\\,1536*round((PTS+S-1536-(-256))/1536)+(-256)+1536-S-(0)\\,ld(0)))+N,atrim=start_pts=67200,aresample=sample_rate=48000",
    "-ac:1",
    "2",
    "-c:1",
    "libopus",
    "-b:1",
    "160k",
    "-bsf:1",
    "noise=drop=lt(n\\,50)",
    "-c:2",
    "copy",
    "-bsf:2",
    "noise=drop=if(eq(pts\\,nopts)\\,lt(dts\\,4000)\\,lt(pts\\,4000))",
    "-strict",
    "experimental",
    "-avoid_negative_ts",
    "disabled",
    "-max_interleave_delta",
    "10000000",
    "-f",
    "matroska",
    "pipe:1",
];
const OLD_C: &[&str] = &[
    "-nostdin",
    "-n",
    "-copyts",
    "-noaccurate_seek",
    "-f",
    "mpegts",
    "-protocol_whitelist",
    "http,tcp",
    "-i",
    "http://127.0.0.1:41234/s/3f9a0c",
    "-map",
    "0:0",
    "-map",
    "0:1",
    "-map",
    "0:2",
    "-c:0",
    "copy",
    "-filter:1",
    "asetpts=expr=0+N,aresample=sample_rate=48000",
    "-ac:1",
    "2",
    "-c:1",
    "libopus",
    "-b:1",
    "160k",
    "-c:2",
    "copy",
    "-strict",
    "experimental",
    "-avoid_negative_ts",
    "disabled",
    "-max_interleave_delta",
    "10000000",
    "-f",
    "matroska",
    "pipe:1",
];
const OLD_D: &[&str] = &[
    "-nostdin",
    "-n",
    "-copyts",
    "-noaccurate_seek",
    "-ss",
    "1.00",
    "-hwaccel",
    "cuda",
    "-hwaccel_output_format",
    "cuda",
    "-f",
    "matroska",
    "-protocol_whitelist",
    "http,tcp",
    "-i",
    "http://127.0.0.1:41234/s/3f9a0c",
    "-map",
    "0:V:0",
    "-an",
    "-sn",
    "-dn",
    "-fps_mode",
    "passthrough",
    "-vf",
    "trim=start=2.000003",
    "-c:v",
    "hevc_nvenc",
    "-preset",
    "p4",
    "-cq",
    "30",
    "-rc-lookahead",
    "32",
    "-spatial-aq",
    "1",
    "-force_key_frames",
    "2.000003",
    "-forced-idr",
    "1",
    "-avoid_negative_ts",
    "disabled",
    "-f",
    "segment",
    "-segment_times",
    "999999",
    "-segment_start_number",
    "1",
    "-segment_format",
    "matroska",
    "-segment_list",
    "v.csv",
    "-segment_list_type",
    "csv",
    "v%04d.mkv",
    "-map",
    "0:1",
    "-c:0",
    "copy",
    "-strict",
    "experimental",
    "-avoid_negative_ts",
    "disabled",
    "-max_interleave_delta",
    "10000000",
    "-f",
    "matroska",
    "pipe:1",
];
const OLD_E: &[&str] = &[
    "-nostdin",
    "-n",
    "-copyts",
    "-noaccurate_seek",
    "-f",
    "matroska",
    "-protocol_whitelist",
    "http,tcp",
    "-i",
    "http://127.0.0.1:41234/s/3f9a0c",
    "-map",
    "0:V:0",
    "-an",
    "-sn",
    "-dn",
    "-fps_mode",
    "passthrough",
    "-c:v",
    "libsvtav1",
    "-preset",
    "10",
    "-crf",
    "35",
    "-avoid_negative_ts",
    "disabled",
    "-f",
    "segment",
    "-segment_times",
    "999999",
    "-segment_start_number",
    "0",
    "-segment_format",
    "matroska",
    "-segment_list",
    "v.csv",
    "-segment_list_type",
    "csv",
    "v%04d.mkv",
    "-strict",
    "experimental",
    "-avoid_negative_ts",
    "disabled",
    "-max_interleave_delta",
    "10000000",
    "-f",
    "matroska",
    "pipe:1",
];
const OLD_F: &[&str] = &[
    "-nostdin",
    "-n",
    "-copyts",
    "-noaccurate_seek",
    "-hwaccel",
    "qsv",
    "-hwaccel_device",
    "/dev/dri/renderD128",
    "-hwaccel_output_format",
    "qsv",
    "-f",
    "matroska",
    "-protocol_whitelist",
    "http,tcp",
    "-i",
    "http://127.0.0.1:41234/s/3f9a0c",
    "-map",
    "0:V:0",
    "-an",
    "-sn",
    "-dn",
    "-fps_mode",
    "passthrough",
    "-c:v",
    "hevc_qsv",
    "-b:v",
    "4M",
    "-force_key_frames",
    "1.500000",
    "-forced_idr",
    "1",
    "-avoid_negative_ts",
    "disabled",
    "-f",
    "segment",
    "-segment_times",
    "1.500000",
    "-segment_start_number",
    "0",
    "-segment_format",
    "matroska",
    "-segment_list",
    "v.csv",
    "-segment_list_type",
    "csv",
    "v%04d.mkv",
    "-map",
    "0:1",
    "-c:0",
    "copy",
    "-strict",
    "experimental",
    "-avoid_negative_ts",
    "disabled",
    "-max_interleave_delta",
    "10000000",
    "-f",
    "matroska",
    "pipe:1",
];
const OLD_G: &[&str] = &[
    "-nostdin",
    "-n",
    "-copyts",
    "-noaccurate_seek",
    "-hwaccel",
    "d3d11va",
    "-hwaccel_output_format",
    "d3d11",
    "-f",
    "matroska",
    "-protocol_whitelist",
    "http,tcp",
    "-i",
    "http://127.0.0.1:41234/s/3f9a0c",
    "-map",
    "0:V:0",
    "-an",
    "-sn",
    "-dn",
    "-fps_mode",
    "passthrough",
    "-c:v",
    "hevc_amf",
    "-b:v",
    "6M",
    "-force_key_frames",
    "2.000000",
    "-forced_idr",
    "1",
    "-avoid_negative_ts",
    "disabled",
    "-f",
    "segment",
    "-segment_times",
    "2.000000",
    "-segment_start_number",
    "0",
    "-segment_format",
    "matroska",
    "-segment_list",
    "v.csv",
    "-segment_list_type",
    "csv",
    "v%04d.mkv",
    "-map",
    "0:1",
    "-c:0",
    "copy",
    "-strict",
    "experimental",
    "-avoid_negative_ts",
    "disabled",
    "-max_interleave_delta",
    "10000000",
    "-f",
    "matroska",
    "pipe:1",
];
const OLD_H: &[&str] = &[
    "-nostdin",
    "-n",
    "-copyts",
    "-noaccurate_seek",
    "-hwaccel",
    "videotoolbox",
    "-hwaccel_output_format",
    "videotoolbox_vld",
    "-f",
    "matroska",
    "-protocol_whitelist",
    "http,tcp",
    "-i",
    "http://127.0.0.1:41234/s/3f9a0c",
    "-map",
    "0:V:0",
    "-an",
    "-sn",
    "-dn",
    "-fps_mode",
    "passthrough",
    "-c:v",
    "hevc_videotoolbox",
    "-b:v",
    "2M",
    "-force_key_frames",
    "2.000003,4.000003",
    "-avoid_negative_ts",
    "disabled",
    "-f",
    "segment",
    "-segment_times",
    "2.000003,4.000003",
    "-segment_start_number",
    "0",
    "-segment_format",
    "matroska",
    "-segment_list",
    "v.csv",
    "-segment_list_type",
    "csv",
    "v%04d.mkv",
    "-map",
    "0:1",
    "-c:0",
    "copy",
    "-strict",
    "experimental",
    "-avoid_negative_ts",
    "disabled",
    "-max_interleave_delta",
    "10000000",
    "-f",
    "matroska",
    "pipe:1",
];
const OLD_I: &[&str] = &[
    "-nostdin",
    "-n",
    "-copyts",
    "-noaccurate_seek",
    "-ss",
    "0.40",
    "-f",
    "matroska",
    "-protocol_whitelist",
    "http,tcp",
    "-i",
    "http://127.0.0.1:41234/s/3f9a0c",
    "-map",
    "0:0",
    "-map",
    "0:1",
    "-c:0",
    "copy",
    "-bsf:0",
    "noise=drop=if(eq(pts\\,nopts)\\,lt(dts\\,600)\\,lt(pts\\,600))",
    "-filter:1",
    "asetpts=expr=st(0\\,if(eq(N\\,0)\\,1536*round((PTS+S-1536-(-256))/1536)+(-256)+1536-S-(0)\\,ld(0)))+N,atrim=start_pts=0,aresample=sample_rate=48000",
    "-ac:1",
    "2",
    "-c:1",
    "libopus",
    "-b:1",
    "160k",
    "-bsf:1",
    "noise=drop=lt(n\\,30)",
    "-strict",
    "experimental",
    "-avoid_negative_ts",
    "disabled",
    "-max_interleave_delta",
    "10000000",
    "-f",
    "matroska",
    "pipe:1",
];

/// The old argv with the log level and the progress report after
/// `-nostdin -n`. Case e's old argv
/// also ended in an empty side output, which let ffmpeg map streams on its
/// own; a pass with no side tracks now writes none.
fn expected(name: char) -> Vec<String> {
    let old = match name {
        'a' => OLD_A,
        'b' => OLD_B,
        'c' => OLD_C,
        'd' => OLD_D,
        'e' => OLD_E,
        'f' => OLD_F,
        'g' => OLD_G,
        'h' => OLD_H,
        'i' => OLD_I,
        _ => unreachable!(),
    };
    let mut v: Vec<String> = old.iter().map(|s| s.to_string()).collect();
    v.splice(2..2, ["-loglevel", "level+info", "-progress", "pipe:2"].map(String::from));
    // A pass with video keeps the stored orientation, as an input option.
    if v.iter().any(|a| a == "segment") {
        let input = v.iter().position(|a| a == "-f").unwrap();
        v.insert(input, "-noautorotate".into());
    }
    // A software encoder is handed 4:2:0 only, at the source's depth too.
    for a in v.iter_mut().filter(|a| a.contains("format=pix_fmts=")) {
        *a = a.replace("yuv420p10le|yuv422p10le|yuv444p10le", "yuv420p10le").replace("yuv420p|yuv422p|yuv444p", "yuv420p");
    }
    let software = v.iter().position(|a| a == "-c:v").is_some_and(|at| ["libx265", "libsvtav1", "libaom-av1"].contains(&v[at + 1].as_str()));
    if software {
        match v.iter().position(|a| a == "-vf") {
            Some(at) if v[at + 1].contains("format=") => {}
            Some(at) => v[at + 1] = format!("{},format=pix_fmts=yuv420p|yuv420p10le", v[at + 1]),
            None => {
                let at = v.iter().position(|a| a == "-c:v").unwrap();
                v.splice(at..at, ["-vf", "format=pix_fmts=yuv420p|yuv420p10le"].map(String::from));
            }
        }
    }
    // The colour description goes onto the frames, last in the video's
    // filters, instead of as output options that convert the pixels.
    let mut colour = vec![];
    for (flag, key) in [("-color_primaries", "color_primaries"), ("-color_trc", "color_trc"), ("-colorspace", "colorspace"), ("-color_range", "range")] {
        if let Some(at) = v.iter().position(|a| a == flag) {
            colour.push(format!("{key}={}", v[at + 1]));
            v.drain(at..at + 2);
        }
    }
    if !colour.is_empty() {
        let step = format!("setparams={}", colour.join(":"));
        match v.iter().position(|a| a == "-vf") {
            Some(at) => v[at + 1] = format!("{},{step}", v[at + 1]),
            None => {
                let at = v.iter().position(|a| a == "-c:v").unwrap();
                v.splice(at..at, ["-vf".to_string(), step]);
            }
        }
    }
    // The video encoder takes the demuxer's time base.
    if let Some(at) = v.iter().position(|a| a == "passthrough") {
        v.splice(at + 1..at + 1, ["-enc_time_base:v", "demux"].map(String::from));
    }
    // An Opus track keeps its source times: no restart at 0, a resumed run
    // moves every frame by its first frame's offset, and a resampler at the
    // source's rate fills gaps ahead of the cut.
    for a in v.iter_mut().filter(|a| a.contains("aresample=")) {
        let fixed = a.replace("asetpts=expr=0+N,", "").replace("-S-(0)\\,ld(0)))+N", "-S-PTS\\,ld(0)))+PTS");
        let mut steps: Vec<String> = fixed.split(',').map(String::from).collect();
        let at = steps.iter().position(|s| s.starts_with("atrim=")).or_else(|| steps.iter().position(|s| s.starts_with("aresample="))).unwrap();
        steps.insert(at, "aresample=async=1:min_hard_comp=0.02".into());
        *a = steps.join(",");
    }
    // An Opus track names its Vorbis layout in the filter chain instead of
    // `-ac` (these old passes are all stereo).
    while let Some(at) = v.iter().position(|a| a.starts_with("-ac:")) {
        let i = v[at][4..].to_string();
        assert_eq!(v[at + 1], "2");
        let chain = v.iter().position(|a| *a == format!("-filter:{i}")).unwrap() + 1;
        v[chain].push_str(",aformat=channel_layouts=stereo");
        v.drain(at..at + 2);
    }
    if name == 'e' {
        let side = ["-strict", "experimental", "-avoid_negative_ts", "disabled", "-max_interleave_delta", "10000000", "-f", "matroska", "pipe:1"];
        assert!(v.ends_with(&side.map(String::from)));
        v.truncate(v.len() - side.len());
    } else {
        // No track's flags are named: the side output says so itself, or
        // ffmpeg would flag the first track of a kind default.
        let at = v.iter().rposition(|a| a == "-strict").unwrap();
        v.splice(at..at, KEEP_FLAGS.map(String::from));
    }
    v
}

/// What a side output that names no track's flags says instead.
const KEEP_FLAGS: [&str; 2] = ["-disposition:0", "+0"];

#[test]
fn every_pass_matches_the_old_composer_on_every_release_and_os() {
    for release in RELEASES {
        for os in OSES {
            for name in CASES {
                let spec = case(name);
                let r = run(&spec, release, os);
                // AMF decodes through D3D11VA (Windows); VideoToolbox is macOS.
                if (name == 'g' && os != Os::Windows) || (name == 'h' && os != Os::Macos) {
                    assert_eq!(r.unwrap_err().code, codes::HWACCEL, "{name} {release} {os:?}");
                    continue;
                }
                let c = r.unwrap_or_else(|e| panic!("{name} {release} {os:?}: {e:?}"));
                assert_eq!(c.argv, expected(name), "{name} {release} {os:?}");
                let shown: Vec<String> = c
                    .argv
                    .iter()
                    .map(|a| {
                        if a == URL {
                            "<source>".into()
                        } else if a == DEVICE {
                            "gpu0".into()
                        } else {
                            a.clone()
                        }
                    })
                    .collect();
                assert_eq!(c.shown, shown, "{name}");
                assert_eq!(c.stdout, name != 'e', "{name}");
                assert_eq!(c.segment_list, spec.video.as_ref().map(|_| SEGMENT_LIST), "{name}");
            }
        }
    }
}

/// A mapped source file replaces only the input: the file protocol alone
/// is allowed, the path goes in whole behind an explicit `file:` as the
/// value of `-i` and logs show `<source>`; everything else is the link
/// pass's argv.
#[test]
fn a_file_input_changes_only_the_input() {
    let d = devices();
    for name in CASES {
        let spec = case(name);
        for path in ["/mnt/media/a.mkv", "-x.mkv", "/m/with space/'q\"/x:y.mkv", "/m/file:x", "C:\\Media\\x.mkv", "\\\\nas\\share\\x.mkv", "/m/ü/日本.mkv"] {
            let dialect = Dialect::for_build(Some(RELEASES[1]), Os::Linux).unwrap();
            let Ok(link) = translate(
                &spec,
                &dialect,
                &PassContext {
                    input: Input::Link(URL),
                    devices: &d,
                    filters: Filters::Unknown,
                    decoders: Default::default(),
                    encoders: Default::default(),
                    fork: None,
                },
            ) else {
                continue;
            };
            let file = translate(
                &spec,
                &dialect,
                &PassContext {
                    input: Input::File(path),
                    devices: &d,
                    filters: Filters::Unknown,
                    decoders: Default::default(),
                    encoders: Default::default(),
                    fork: None,
                },
            )
            .unwrap();
            let i = link.argv.iter().position(|a| a == URL).unwrap();
            let mut want = link.argv.clone();
            want[i - 2..=i].clone_from_slice(&["file".to_string(), "-i".to_string(), format!("file:{path}")]);
            assert_eq!(file.argv, want, "{name} {path}");
            assert_eq!(file.argv.iter().filter(|a| a.contains(path)).count(), 1, "the path is one argument and nowhere else");
            let mut shown = link.shown.clone();
            shown[i - 2] = "file".into();
            assert_eq!(file.shown, shown, "{name}");
            assert!(!file.shown.iter().any(|a| a.contains(path)));
        }
    }
}

/// The settings the old composer never wrote: tune, film grain, key
/// interval, colour and HDR metadata, libaom's speed.
#[test]
fn encoder_settings_are_written_in_each_encoders_spelling() {
    let mastering =
        MasteringDisplay { red: [35400, 14600], green: [8500, 39850], blue: [6550, 2300], white: [15635, 16450], max_luminance: 10_000_000, min_luminance: 50 };
    let hdr = Hdr { mastering: Some(mastering), content_light: Some(ContentLight { max_cll: 1000, max_fall: 400 }) };
    let colour = Colour { primaries: Some(Primaries::Bt2020), transfer: Some(Transfer::Smpte2084), matrix: Some(Matrix::Bt2020Nc), range: Some(Range::Tv) };
    let settings = |v: VideoEncode| {
        let c = linux(&pass(SourceFormat::Matroska, 0, Some(v), vec![])).unwrap();
        let from = c.argv.iter().position(|a| a == "-c:v").unwrap();
        let to = c.argv.iter().position(|a| a == "-avoid_negative_ts").unwrap();
        c.argv[from..to].to_vec()
    };
    let svt = VideoEncode {
        rate: Some(RateControl::Crf { value: 30 }),
        preset: Some(Preset::SvtAv1 { level: 6 }),
        tune: Some(Tune::SvtAv1 { metric: SvtAv1Tune::Ssim }),
        film_grain: Some(8),
        tuning: None,
        key_interval: Some(240),
        colour: Some(colour),
        hdr: Some(hdr),
        key_frames_us: vec![1_000_000],
        ..video(VideoEncoder::SvtAv1)
    };
    assert_eq!(
        settings(svt),
        [
            "-c:v",
            "libsvtav1",
            "-preset",
            "6",
            "-crf",
            "30",
            "-g",
            "240",
            "-svtav1-params",
            "tune=2:film-grain=8:mastering-display=G(0.17000,0.79700)B(0.13100,0.04600)R(0.70800,0.29200)WP(0.31270,0.32900)L(1000.0000,0.0050):content-light=1000,400",
            "-force_key_frames",
            "1.000000",
        ]
    );
    let x265 = VideoEncode {
        rate: Some(RateControl::Crf { value: 20 }),
        preset: Some(Preset::X265 { speed: X265Speed::Slow }),
        tune: Some(Tune::X265 { tune: X265Tune::Grain }),
        colour: Some(Colour { primaries: Some(Primaries::Bt709), ..Colour::default() }),
        hdr: Some(hdr),
        ..video(VideoEncoder::X265)
    };
    assert_eq!(
        settings(x265),
        [
            "-c:v",
            "libx265",
            "-preset",
            "slow",
            "-crf",
            "20",
            "-tune",
            "grain",
            "-x265-params",
            "master-display=G(8500,39850)B(6550,2300)R(35400,14600)WP(15635,16450)L(10000000,50):max-cll=1000,400",
        ]
    );
    let aom = VideoEncode {
        rate: Some(RateControl::Crf { value: 32 }),
        preset: Some(Preset::Aom { cpu_used: 4 }),
        key_frames_us: vec![2_000_000],
        ..video(VideoEncoder::Aom)
    };
    // libaom makes every forced key frame a key frame: no IDR option.
    assert_eq!(settings(aom), ["-c:v", "libaom-av1", "-cpu-used", "4", "-crf", "32", "-force_key_frames", "2.000000"]);
    let odd = VideoEncode { rate: Some(RateControl::Bitrate { bits_per_second: 1_500_500 }), ..video(VideoEncoder::Av1Vaapi) };
    assert_eq!(settings(odd), ["-c:v", "av1_vaapi", "-b:v", "1500500"]);
}

/// A pass that carries Dolby Vision turns it on explicitly, after the
/// encoder's own parameters; a pass without it writes no option at all.
#[test]
fn dolby_vision_is_turned_on_explicitly_on_svt_aom_and_x265_and_refused_elsewhere() {
    let colour = Colour { primaries: Some(Primaries::Bt2020), transfer: Some(Transfer::Smpte2084), matrix: Some(Matrix::Bt2020Nc), range: Some(Range::Tv) };
    let hdr = Hdr { mastering: None, content_light: Some(ContentLight { max_cll: 1000, max_fall: 400 }) };
    let settings = |v: VideoEncode| {
        let c = linux(&pass(SourceFormat::Matroska, 0, Some(v), vec![])).unwrap();
        let from = c.argv.iter().position(|a| a == "-c:v").unwrap();
        let to = c.argv.iter().position(|a| a == "-avoid_negative_ts").unwrap();
        c.argv[from..to].to_vec()
    };
    let svt = VideoEncode {
        rate: Some(RateControl::Crf { value: 30 }),
        preset: Some(Preset::SvtAv1 { level: 6 }),
        colour: Some(colour),
        hdr: Some(hdr),
        dolby_vision: true,
        key_frames_us: vec![1_000_000],
        ..video(VideoEncoder::SvtAv1)
    };
    assert_eq!(
        settings(svt.clone()),
        ["-c:v", "libsvtav1", "-preset", "6", "-crf", "30", "-svtav1-params", "content-light=1000,400", "-dolbyvision", "1", "-force_key_frames", "1.000000",]
    );
    let without = settings(VideoEncode { dolby_vision: false, ..svt.clone() });
    assert!(!without.iter().any(|a| a == "-dolbyvision"));
    let aom = VideoEncode { rate: Some(RateControl::Crf { value: 32 }), dolby_vision: true, ..video(VideoEncoder::Aom) };
    assert_eq!(settings(aom), ["-c:v", "libaom-av1", "-crf", "32", "-dolbyvision", "1"]);
    // x265 over the VBV its Dolby Vision profiles need.
    let x265 = VideoEncode {
        rate: Some(RateControl::Crf { value: 20 }),
        cap: Some(RateCap { max_kbps: 130_000, buffer_kbits: Some(160_000) }),
        hdr: Some(hdr),
        dolby_vision: true,
        ..video(VideoEncoder::X265)
    };
    assert_eq!(
        settings(x265.clone()),
        ["-c:v", "libx265", "-crf", "20", "-maxrate", "130000k", "-bufsize", "160000k", "-x265-params", "max-cll=1000,400", "-dolbyvision", "1"]
    );
    let uncapped = linux(&pass(SourceFormat::Matroska, 0, Some(VideoEncode { cap: None, ..x265.clone() }), vec![])).unwrap_err();
    assert_eq!(uncapped.code, codes::DOLBY_VISION);
    for encoder in [VideoEncoder::HevcNvenc, VideoEncoder::Av1Vaapi, VideoEncoder::HevcVideotoolbox, VideoEncoder::HevcQsv] {
        let refused = linux(&pass(SourceFormat::Matroska, 0, Some(VideoEncode { dolby_vision: true, ..video(encoder) }), vec![])).unwrap_err();
        assert_eq!(refused.code, codes::DOLBY_VISION, "{encoder:?}");
    }
    let eight = VideoEncode {
        bit_depth: BitDepth::Eight,
        colour: Some(Colour { transfer: Some(Transfer::Bt709), ..Colour::default() }),
        dolby_vision: true,
        ..video(VideoEncoder::SvtAv1)
    };
    assert_eq!(linux(&pass(SourceFormat::Matroska, 0, Some(eight), vec![])).unwrap_err().code, codes::DOLBY_VISION);
}

fn tuned(encoder: VideoEncoder, f: impl FnOnce(&mut VideoEncode)) -> PassSpec {
    let mut v = video(encoder);
    f(&mut v);
    pass(SourceFormat::Matroska, 0, Some(v), vec![])
}

fn params_of(spec: &PassSpec, name: &str) -> Result<Vec<String>, &'static str> {
    let c = linux(spec).map_err(|e| e.code)?;
    Ok(c.argv.windows(2).filter(|w| w[0] == name).map(|w| w[1].clone()).collect())
}

fn svt(t: SvtAv1Tuning) -> impl FnOnce(&mut VideoEncode) {
    move |v| v.tuning = Some(Tuning::SvtAv1(t))
}

fn qm(min: u8, max: u8, chroma: Option<QmLevels>) -> QuantMatrices {
    QuantMatrices { min, max, chroma }
}

fn noise(strength: u8, chroma: Option<u8>, chroma_from_luma: bool, size: Option<u8>) -> NoiseSynthesis {
    NoiseSynthesis { strength, chroma, chroma_from_luma, size }
}

fn x265(t: X265Tuning) -> impl FnOnce(&mut VideoEncode) {
    move |v| v.tuning = Some(Tuning::X265(t))
}

#[test]
fn svt_av1_tuning_is_written_as_its_parameters() {
    let vb = |strength, octile, curve| Some(VarianceBoost { strength, octile, curve });
    let cases: Vec<(SvtAv1Tuning, Option<u8>, &str)> = vec![
        (SvtAv1Tuning::default(), None, ""),
        (SvtAv1Tuning { sharpness: Some(-7), ..Default::default() }, None, "sharpness=-7"),
        (SvtAv1Tuning { sharpness: Some(7), ..Default::default() }, None, "sharpness=7"),
        (SvtAv1Tuning { sharpness: Some(0), ..Default::default() }, None, "sharpness=0"),
        (SvtAv1Tuning { film_grain_denoise: Some(false), ..Default::default() }, Some(10), "film-grain=10:film-grain-denoise=0"),
        (SvtAv1Tuning { film_grain_denoise: Some(true), ..Default::default() }, Some(10), "film-grain=10:film-grain-denoise=1"),
        (SvtAv1Tuning { variance_boost: vb(None, None, None), ..Default::default() }, None, "enable-variance-boost=1"),
        (
            SvtAv1Tuning { variance_boost: vb(Some(1), Some(8), Some(VarianceCurve::Default)), ..Default::default() },
            None,
            "enable-variance-boost=1:variance-boost-strength=1:variance-octile=8:variance-boost-curve=0",
        ),
        (
            SvtAv1Tuning { variance_boost: vb(Some(4), Some(1), Some(VarianceCurve::LowMediumContrast)), ..Default::default() },
            None,
            "enable-variance-boost=1:variance-boost-strength=4:variance-octile=1:variance-boost-curve=1",
        ),
        (SvtAv1Tuning { quant_matrices: Some(QuantMatrices { min: 0, max: 15, chroma: None }), ..Default::default() }, None, "enable-qm=1:qm-min=0:qm-max=15"),
        (SvtAv1Tuning { quant_matrices: Some(QuantMatrices { min: 8, max: 8, chroma: None }), ..Default::default() }, None, "enable-qm=1:qm-min=8:qm-max=8"),
        (SvtAv1Tuning { ac_bias_tenths: Some(0), ..Default::default() }, None, "ac-bias=0.0"),
        (SvtAv1Tuning { ac_bias_tenths: Some(5), ..Default::default() }, None, "ac-bias=0.5"),
        (SvtAv1Tuning { ac_bias_tenths: Some(80), ..Default::default() }, None, "ac-bias=8.0"),
        (
            SvtAv1Tuning {
                film_grain_denoise: Some(false),
                sharpness: Some(1),
                variance_boost: vb(Some(2), Some(6), None),
                quant_matrices: Some(QuantMatrices { min: 5, max: 15, chroma: None }),
                ac_bias_tenths: Some(12),
                ..Default::default()
            },
            Some(8),
            "film-grain=8:film-grain-denoise=0:sharpness=1:enable-variance-boost=1:variance-boost-strength=2:variance-octile=6:enable-qm=1:qm-min=5:qm-max=15:ac-bias=1.2",
        ),
        (
            SvtAv1Tuning { variance_boost: vb(None, None, Some(VarianceCurve::Pq)), ..Default::default() },
            None,
            "enable-variance-boost=1:variance-boost-curve=3",
        ),
        (
            SvtAv1Tuning { quant_matrices: Some(QuantMatrices { min: 4, max: 10, chroma: Some(QmLevels { min: 0, max: 15 }) }), ..Default::default() },
            None,
            "enable-qm=1:qm-min=4:qm-max=10:chroma-qm-min=0:chroma-qm-max=15",
        ),
        (
            SvtAv1Tuning { quant_matrices: Some(QuantMatrices { min: 15, max: 15, chroma: Some(QmLevels { min: 14, max: 15 }) }), ..Default::default() },
            None,
            "enable-qm=1:qm-min=15:qm-max=15:chroma-qm-min=14:chroma-qm-max=15",
        ),
        (SvtAv1Tuning { qp_scale_compress_hundredths: Some(0), ..Default::default() }, None, "qp-scale-compress-strength=0.00"),
        (SvtAv1Tuning { qp_scale_compress_hundredths: Some(125), ..Default::default() }, None, "qp-scale-compress-strength=1.25"),
        (SvtAv1Tuning { qp_scale_compress_hundredths: Some(800), ..Default::default() }, None, "qp-scale-compress-strength=8.00"),
        (SvtAv1Tuning { noise_norm: Some(0), ..Default::default() }, None, "noise-norm-strength=0"),
        (SvtAv1Tuning { noise_norm: Some(4), ..Default::default() }, None, "noise-norm-strength=4"),
        (SvtAv1Tuning { sharp_tx: Some(false), ..Default::default() }, None, "sharp-tx=0"),
        (SvtAv1Tuning { sharp_tx: Some(true), ..Default::default() }, None, "sharp-tx=1"),
        (SvtAv1Tuning { tx_bias: Some(TxBias::Off), ..Default::default() }, None, "tx-bias=0"),
        (SvtAv1Tuning { tx_bias: Some(TxBias::Full), ..Default::default() }, None, "tx-bias=1"),
        (SvtAv1Tuning { tx_bias: Some(TxBias::SizeOnly), ..Default::default() }, None, "tx-bias=2"),
        (SvtAv1Tuning { tx_bias: Some(TxBias::InterpolationOnly), ..Default::default() }, None, "tx-bias=3"),
        (SvtAv1Tuning { complex_hvs: Some(false), ..Default::default() }, None, "complex-hvs=0"),
        (SvtAv1Tuning { complex_hvs: Some(true), ..Default::default() }, None, "complex-hvs=1"),
        (SvtAv1Tuning { temporal_filter: Some(TemporalFilter::Off), ..Default::default() }, None, "enable-tf=0"),
        (SvtAv1Tuning { temporal_filter: Some(TemporalFilter::On), ..Default::default() }, None, "enable-tf=1"),
        (SvtAv1Tuning { temporal_filter: Some(TemporalFilter::Adaptive), ..Default::default() }, None, "enable-tf=2"),
        (SvtAv1Tuning { tf_strength: Some(0), kf_tf_strength: Some(4), ..Default::default() }, None, "tf-strength=0:kf-tf-strength=4"),
        (SvtAv1Tuning { temporal_filter: Some(TemporalFilter::On), tf_strength: Some(4), ..Default::default() }, None, "enable-tf=1:tf-strength=4"),
        (SvtAv1Tuning { qm_psnr: Some(false), ..Default::default() }, None, "enable-qmpsnr=0"),
        (SvtAv1Tuning { qm_psnr: Some(true), ..Default::default() }, None, "enable-qmpsnr=1"),
        (SvtAv1Tuning { noise_adaptive_filtering: Some(NoiseAdaptiveFiltering::Off), ..Default::default() }, None, "noise-adaptive-filtering=0"),
        (SvtAv1Tuning { noise_adaptive_filtering: Some(NoiseAdaptiveFiltering::CdefAndRestoration), ..Default::default() }, None, "noise-adaptive-filtering=1"),
        (SvtAv1Tuning { noise_adaptive_filtering: Some(NoiseAdaptiveFiltering::CdefOnly), ..Default::default() }, None, "noise-adaptive-filtering=3"),
        (SvtAv1Tuning { noise_adaptive_filtering: Some(NoiseAdaptiveFiltering::RestorationOnly), ..Default::default() }, None, "noise-adaptive-filtering=4"),
        (SvtAv1Tuning { cdef_scaling: Some(1), ..Default::default() }, None, "cdef-scaling=1"),
        (SvtAv1Tuning { cdef_scaling: Some(30), ..Default::default() }, None, "cdef-scaling=30"),
        (SvtAv1Tuning { cdef_off: true, restoration_off: true, ..Default::default() }, None, "enable-cdef=0:enable-restoration=0"),
        (SvtAv1Tuning { luminance_qp_bias: Some(0), ..Default::default() }, None, "luminance-qp-bias=0"),
        (SvtAv1Tuning { luminance_qp_bias: Some(100), ..Default::default() }, None, "luminance-qp-bias=100"),
        (SvtAv1Tuning { max_tx_32: true, ..Default::default() }, None, "max-tx-size=32"),
        (SvtAv1Tuning { noise: Some(noise(1, None, false, None)), ..Default::default() }, None, "noise=1"),
        (SvtAv1Tuning { noise: Some(noise(200, Some(0), false, Some(0))), ..Default::default() }, None, "noise=200:noise-chroma=0:noise-size=0"),
        (
            SvtAv1Tuning { noise: Some(noise(50, Some(200), true, Some(13))), ..Default::default() },
            None,
            "noise=50:noise-chroma=200:noise-chroma-from-luma=1:noise-size=13",
        ),
    ];
    for (t, grain, want) in cases {
        let spec = tuned(VideoEncoder::SvtAv1, |v| {
            v.film_grain = grain;
            svt(t)(v);
        });
        let want: Vec<String> = if want.is_empty() { vec![] } else { vec![want.into()] };
        assert_eq!(params_of(&spec, "-svtav1-params"), Ok(want), "{t:?}");
    }
    // Tuning follows the thread bound and tune, and comes before HDR.
    let mut spec = tuned(VideoEncoder::SvtAv1, |v| {
        v.rate = Some(RateControl::Crf { value: 28 });
        v.tune = Some(Tune::SvtAv1 { metric: SvtAv1Tune::MsSsim });
        v.hdr = Some(Hdr { mastering: None, content_light: Some(ContentLight { max_cll: 1000, max_fall: 400 }) });
        svt(SvtAv1Tuning { noise_norm: Some(2), ..Default::default() })(v);
    });
    spec.threads = Some(6);
    assert_eq!(params_of(&spec, "-svtav1-params"), Ok(vec!["lp=4:tune=4:noise-norm-strength=2:content-light=1000,400".into()]));
    // Settings that need a tune, a depth or a transfer.
    let cases: Vec<(PassSpec, &str)> = vec![
        (svt_with(Some(SvtAv1Tune::FilmGrain), BitDepth::Source, None, SvtAv1Tuning::default()), "tune=6"),
        (
            svt_with(
                Some(SvtAv1Tune::FilmGrain),
                BitDepth::Source,
                None,
                SvtAv1Tuning { variance_boost: Some(VarianceBoost { strength: None, octile: Some(6), curve: None }), ..Default::default() },
            ),
            "tune=6:enable-variance-boost=1:variance-octile=6",
        ),
        (svt_with(Some(SvtAv1Tune::Ssim), BitDepth::Source, None, SvtAv1Tuning { alt_ssim: true, ..Default::default() }), "tune=2:alt-ssim-tuning=1"),
        (svt_with(None, BitDepth::Ten, None, SvtAv1Tuning { ten_bit_decisions: true, ..Default::default() }), "hbd-mds=1"),
        (
            svt_with(
                None,
                BitDepth::Source,
                Some(Transfer::Smpte2084),
                SvtAv1Tuning { variance_boost: Some(VarianceBoost { strength: Some(3), octile: None, curve: Some(VarianceCurve::Pq) }), ..Default::default() },
            ),
            "enable-variance-boost=1:variance-boost-strength=3:variance-boost-curve=3",
        ),
    ];
    for (spec, want) in cases {
        assert_eq!(params_of(&spec, "-svtav1-params"), Ok(vec![want.into()]), "{spec:?}");
    }
}

/// An SVT-AV1 pass with a tune, a depth and a transfer.
fn svt_with(metric: Option<SvtAv1Tune>, depth: BitDepth, transfer: Option<Transfer>, t: SvtAv1Tuning) -> PassSpec {
    tuned(VideoEncoder::SvtAv1, |v| {
        v.tune = metric.map(|metric| Tune::SvtAv1 { metric });
        v.bit_depth = depth;
        v.colour = transfer.map(|transfer| Colour { primaries: None, transfer: Some(transfer), matrix: None, range: None });
        svt(t)(v);
    })
}

#[test]
fn x265_tuning_is_written_as_its_parameters() {
    use X265AqMode::*;
    let slow = |v: &mut VideoEncode| v.preset = Some(Preset::X265 { speed: X265Speed::Slow });
    let cases: Vec<(X265Tuning, &str)> = vec![
        (X265Tuning::default(), ""),
        (X265Tuning { psy_rd_hundredths: Some(0), ..Default::default() }, "psy-rd=0.00"),
        (X265Tuning { psy_rd_hundredths: Some(150), ..Default::default() }, "psy-rd=1.50"),
        (X265Tuning { psy_rd_hundredths: Some(500), ..Default::default() }, "psy-rd=5.00"),
        (X265Tuning { psy_rdoq_hundredths: Some(5), ..Default::default() }, "psy-rdoq=0.05"),
        (X265Tuning { psy_rdoq_hundredths: Some(5000), ..Default::default() }, "psy-rdoq=50.00"),
        (X265Tuning { aq_mode: Some(Off), ..Default::default() }, "aq-mode=0"),
        (X265Tuning { aq_mode: Some(Variance), ..Default::default() }, "aq-mode=1"),
        (X265Tuning { aq_mode: Some(AutoVariance), ..Default::default() }, "aq-mode=2"),
        (X265Tuning { aq_mode: Some(AutoVarianceDarkBias), ..Default::default() }, "aq-mode=3"),
        (X265Tuning { aq_mode: Some(AutoVarianceEdge), ..Default::default() }, "aq-mode=4"),
        (X265Tuning { aq_strength_hundredths: Some(0), ..Default::default() }, "aq-strength=0.00"),
        (X265Tuning { aq_strength_hundredths: Some(300), ..Default::default() }, "aq-strength=3.00"),
        (X265Tuning { deblock: Some(Deblock { tc: -6, beta: 6 }), ..Default::default() }, "deblock=-6,6"),
        (X265Tuning { deblock: Some(Deblock { tc: 1, beta: -1 }), ..Default::default() }, "deblock=1,-1"),
        (X265Tuning { bframes: Some(0), ..Default::default() }, "bframes=0"),
        (X265Tuning { bframes: Some(16), ..Default::default() }, "bframes=16"),
        (
            X265Tuning {
                psy_rd_hundredths: Some(200),
                psy_rdoq_hundredths: Some(100),
                aq_mode: Some(AutoVarianceDarkBias),
                aq_strength_hundredths: Some(80),
                deblock: Some(Deblock { tc: -1, beta: -1 }),
                bframes: Some(8),
            },
            "psy-rd=2.00:psy-rdoq=1.00:aq-mode=3:aq-strength=0.80:deblock=-1,-1:bframes=8",
        ),
    ];
    for (t, want) in cases {
        let spec = tuned(VideoEncoder::X265, |v| {
            slow(v);
            x265(t)(v);
        });
        let want: Vec<String> = if want.is_empty() { vec![] } else { vec![want.into()] };
        assert_eq!(params_of(&spec, "-x265-params"), Ok(want), "{t:?}");
    }
    // The tune stays its own option; tuning follows the thread bound and
    // comes before HDR.
    let mut spec = tuned(VideoEncoder::X265, |v| {
        v.tune = Some(Tune::X265 { tune: X265Tune::Animation });
        v.hdr = Some(Hdr { mastering: None, content_light: Some(ContentLight { max_cll: 1000, max_fall: 400 }) });
        x265(X265Tuning { aq_mode: Some(AutoVarianceEdge), ..Default::default() })(v);
    });
    spec.threads = Some(4);
    assert_eq!(params_of(&spec, "-tune"), Ok(vec!["animation".into()]));
    assert_eq!(params_of(&spec, "-x265-params"), Ok(vec!["pools=4:frame-threads=2:aq-mode=4:max-cll=1000,400".into()]));
}

/// x265 keeps its own SAO default: a pass cannot set it, and the worker
/// offers no field for it.
#[test]
fn x265_keeps_its_own_sao_default() {
    let slow = |v: &mut VideoEncode| v.preset = Some(Preset::X265 { speed: X265Speed::Slow });
    let mut v = serde_json::to_value(tuned(VideoEncoder::X265, slow)).unwrap();
    v["video"]["tuning"] = serde_json::json!({"kind": "x265", "sao": false});
    let spec: PassSpec = serde_json::from_value(v).unwrap();
    let params = params_of(&spec, "-x265-params").unwrap();
    assert!(params.iter().all(|p| !p.contains("sao")), "{params:?}");
    assert!(!fields::ALL.contains(&"sao"));
}

#[test]
fn tuning_out_of_range_or_on_the_wrong_encoder_is_refused() {
    use VideoEncoder::*;
    let p = codes::ENCODER_PARAMS;
    let preset = |speed| move |v: &mut VideoEncode| v.preset = Some(Preset::X265 { speed });
    let tune = |tune| move |v: &mut VideoEncode| v.tune = Some(Tune::X265 { tune });
    let both = |a: Box<dyn FnOnce(&mut VideoEncode)>, b: Box<dyn FnOnce(&mut VideoEncode)>| {
        move |v: &mut VideoEncode| {
            a(v);
            b(v);
        }
    };
    let svt_t = |t| Box::new(svt(t)) as Box<dyn FnOnce(&mut VideoEncode)>;
    let x_t = |t| Box::new(x265(t)) as Box<dyn FnOnce(&mut VideoEncode)>;
    let vb = |strength, octile, curve| SvtAv1Tuning { variance_boost: Some(VarianceBoost { strength, octile, curve }), ..Default::default() };
    let cases: Vec<(PassSpec, &str)> = vec![
        // Each kind fits one encoder; no tuning on anything else.
        (tuned(X265, svt(SvtAv1Tuning::default())), p),
        (tuned(SvtAv1, x265(X265Tuning::default())), p),
        (tuned(Aom, svt(SvtAv1Tuning::default())), p),
        (tuned(HevcNvenc, x265(X265Tuning::default())), p),
        (tuned(HevcVaapi, x265(X265Tuning::default())), p),
        (tuned(SvtAv1, |v| v.tuning = Some(Tuning::Unknown)), p),
        // SVT-AV1 bounds.
        (tuned(SvtAv1, svt(SvtAv1Tuning { sharpness: Some(8), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { sharpness: Some(-8), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { film_grain_denoise: Some(true), ..Default::default() })), p),
        (tuned(SvtAv1, svt(vb(Some(0), None, None))), p),
        (tuned(SvtAv1, svt(vb(Some(5), None, None))), p),
        (tuned(SvtAv1, svt(vb(None, Some(0), None))), p),
        (tuned(SvtAv1, svt(vb(None, Some(9), None))), p),
        (tuned(SvtAv1, svt(vb(None, None, Some(VarianceCurve::Unknown)))), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { quant_matrices: Some(QuantMatrices { min: 9, max: 8, chroma: None }), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { quant_matrices: Some(QuantMatrices { min: 0, max: 16, chroma: None }), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { ac_bias_tenths: Some(81), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { quant_matrices: Some(qm(0, 15, Some(QmLevels { min: 9, max: 8 }))), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { quant_matrices: Some(qm(0, 15, Some(QmLevels { min: 0, max: 16 }))), ..Default::default() })), p),
        // All levels 15 would turn the matrices off.
        (tuned(SvtAv1, svt(SvtAv1Tuning { quant_matrices: Some(qm(15, 15, Some(QmLevels { min: 15, max: 15 }))), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { qp_scale_compress_hundredths: Some(801), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { noise_norm: Some(5), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { tx_bias: Some(TxBias::Unknown), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { temporal_filter: Some(TemporalFilter::Unknown), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { tf_strength: Some(5), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { kf_tf_strength: Some(5), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { noise_adaptive_filtering: Some(NoiseAdaptiveFiltering::Unknown), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { cdef_scaling: Some(0), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { cdef_scaling: Some(31), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { luminance_qp_bias: Some(101), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { noise: Some(noise(0, None, false, None)), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { noise: Some(noise(201, None, false, None)), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { noise: Some(noise(50, Some(201), false, None)), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { noise: Some(noise(50, None, false, Some(14))), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { noise: Some(noise(50, Some(0), true, None)), ..Default::default() })), p),
        // SVT-AV1 settings another setting would override without a word.
        (
            tuned(
                SvtAv1,
                both(
                    Box::new(|v: &mut VideoEncode| v.film_grain = Some(8)),
                    svt_t(SvtAv1Tuning { noise: Some(noise(50, None, false, None)), ..Default::default() }),
                ),
            ),
            p,
        ),
        (tuned(SvtAv1, svt(SvtAv1Tuning { cdef_off: true, cdef_scaling: Some(10), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { temporal_filter: Some(TemporalFilter::Off), tf_strength: Some(1), ..Default::default() })), p),
        (tuned(SvtAv1, svt(SvtAv1Tuning { temporal_filter: Some(TemporalFilter::Adaptive), kf_tf_strength: Some(1), ..Default::default() })), p),
        (svt_with(None, BitDepth::Source, None, SvtAv1Tuning { ten_bit_decisions: true, ..Default::default() }), p),
        (svt_with(None, BitDepth::Eight, Some(Transfer::Bt709), SvtAv1Tuning { ten_bit_decisions: true, ..Default::default() }), p),
        (svt_with(None, BitDepth::Source, Some(Transfer::Smpte2084), vb(None, None, Some(VarianceCurve::Default))), p),
        (svt_with(None, BitDepth::Source, None, SvtAv1Tuning { alt_ssim: true, ..Default::default() }), p),
        // The MS-SSIM tune sets sharpness, variance boost strength and
        // curve, and the quantisation matrices.
        (svt_with(Some(SvtAv1Tune::MsSsim), BitDepth::Source, None, SvtAv1Tuning { sharpness: Some(2), ..Default::default() }), p),
        (svt_with(Some(SvtAv1Tune::MsSsim), BitDepth::Source, None, vb(Some(2), None, None)), p),
        (svt_with(Some(SvtAv1Tune::MsSsim), BitDepth::Source, None, vb(None, None, Some(VarianceCurve::Default))), p),
        (svt_with(Some(SvtAv1Tune::MsSsim), BitDepth::Source, None, SvtAv1Tuning { quant_matrices: Some(qm(6, 10, None)), ..Default::default() }), p),
        (svt_with(Some(SvtAv1Tune::FilmGrain), BitDepth::Source, None, SvtAv1Tuning { ac_bias_tenths: Some(20), ..Default::default() }), p),
        (svt_with(Some(SvtAv1Tune::FilmGrain), BitDepth::Source, None, SvtAv1Tuning { tx_bias: Some(TxBias::Off), ..Default::default() }), p),
        (svt_with(Some(SvtAv1Tune::FilmGrain), BitDepth::Source, None, SvtAv1Tuning { complex_hvs: Some(false), ..Default::default() }), p),
        (svt_with(Some(SvtAv1Tune::FilmGrain), BitDepth::Source, None, SvtAv1Tuning { temporal_filter: Some(TemporalFilter::On), ..Default::default() }), p),
        (svt_with(Some(SvtAv1Tune::FilmGrain), BitDepth::Source, None, SvtAv1Tuning { tf_strength: Some(1), ..Default::default() }), p),
        (svt_with(Some(SvtAv1Tune::FilmGrain), BitDepth::Source, None, SvtAv1Tuning { cdef_off: true, ..Default::default() }), p),
        (svt_with(Some(SvtAv1Tune::FilmGrain), BitDepth::Source, None, SvtAv1Tuning { restoration_off: true, ..Default::default() }), p),
        (svt_with(Some(SvtAv1Tune::FilmGrain), BitDepth::Source, None, SvtAv1Tuning { cdef_scaling: Some(10), ..Default::default() }), p),
        (tuned(X265, |v| v.tune = Some(Tune::SvtAv1 { metric: SvtAv1Tune::FilmGrain })), p),
        // SVT-AV1's SSIM tunes need a constant rate factor.
        (
            tuned(SvtAv1, |v| {
                v.rate = Some(RateControl::Bitrate { bits_per_second: 4_000_000 });
                v.tune = Some(Tune::SvtAv1 { metric: SvtAv1Tune::MsSsim });
            }),
            p,
        ),
        (
            tuned(SvtAv1, |v| {
                v.rate = Some(RateControl::Bitrate { bits_per_second: 4_000_000 });
                v.tune = Some(Tune::SvtAv1 { metric: SvtAv1Tune::Ssim });
            }),
            p,
        ),
        (tuned(X265, |v| v.tune = Some(Tune::SvtAv1 { metric: SvtAv1Tune::MsSsim })), p),
        // x265 bounds.
        (tuned(X265, x265(X265Tuning { psy_rd_hundredths: Some(501), ..Default::default() })), p),
        (tuned(X265, both(Box::new(preset(X265Speed::Slow)), x_t(X265Tuning { psy_rdoq_hundredths: Some(5001), ..Default::default() }))), p),
        (tuned(X265, x265(X265Tuning { aq_strength_hundredths: Some(301), ..Default::default() })), p),
        (tuned(X265, x265(X265Tuning { aq_mode: Some(X265AqMode::Unknown), ..Default::default() })), p),
        (tuned(X265, x265(X265Tuning { aq_mode: Some(X265AqMode::Off), aq_strength_hundredths: Some(100), ..Default::default() })), p),
        (tuned(X265, x265(X265Tuning { deblock: Some(Deblock { tc: 7, beta: 0 }), ..Default::default() })), p),
        (tuned(X265, x265(X265Tuning { deblock: Some(Deblock { tc: 0, beta: -7 }), ..Default::default() })), p),
        (tuned(X265, both(Box::new(preset(X265Speed::Placebo)), x_t(X265Tuning { bframes: Some(17), ..Default::default() }))), p),
        // psy-rdoq acts only where the preset turns on rdoq-level.
        (tuned(X265, x265(X265Tuning { psy_rdoq_hundredths: Some(100), ..Default::default() })), p),
        (tuned(X265, both(Box::new(preset(X265Speed::Fast)), x_t(X265Tuning { psy_rdoq_hundredths: Some(100), ..Default::default() }))), p),
        // B-frames stay below the preset's lookahead.
        (tuned(X265, x265(X265Tuning { bframes: Some(20), ..Default::default() })), p),
        (tuned(X265, both(Box::new(preset(X265Speed::Ultrafast)), x_t(X265Tuning { bframes: Some(5), ..Default::default() }))), p),
        (tuned(X265, both(Box::new(tune(X265Tune::Zerolatency)), x_t(X265Tuning { bframes: Some(1), ..Default::default() }))), p),
        // Tunes that set psy or aq themselves.
        (tuned(X265, both(Box::new(tune(X265Tune::Psnr)), x_t(X265Tuning { psy_rd_hundredths: Some(100), ..Default::default() }))), p),
        (tuned(X265, both(Box::new(tune(X265Tune::Ssim)), x_t(X265Tuning { psy_rd_hundredths: Some(100), ..Default::default() }))), p),
        (tuned(X265, both(Box::new(tune(X265Tune::Grain)), x_t(X265Tuning { psy_rd_hundredths: Some(100), ..Default::default() }))), p),
        (tuned(X265, both(Box::new(tune(X265Tune::Grain)), x_t(X265Tuning { aq_mode: Some(X265AqMode::Variance), ..Default::default() }))), p),
        (tuned(X265, both(Box::new(tune(X265Tune::Grain)), x_t(X265Tuning { aq_strength_hundredths: Some(50), ..Default::default() }))), p),
    ];
    for (i, (spec, code)) in cases.iter().enumerate() {
        assert_eq!(linux(spec).map_err(|e| e.code), Err(*code), "case {i}: {spec:?}");
    }
    // The edges themselves translate.
    let edges = [
        tuned(X265, both(Box::new(preset(X265Speed::Ultrafast)), x_t(X265Tuning { bframes: Some(4), ..Default::default() }))),
        tuned(X265, both(Box::new(tune(X265Tune::Zerolatency)), x_t(X265Tuning { bframes: Some(0), ..Default::default() }))),
        tuned(X265, both(Box::new(tune(X265Tune::Grain)), x_t(X265Tuning { deblock: Some(Deblock { tc: -2, beta: -2 }), ..Default::default() }))),
        tuned(
            X265,
            both(Box::new(tune(X265Tune::Animation)), x_t(X265Tuning { psy_rd_hundredths: Some(40), aq_strength_hundredths: Some(40), ..Default::default() })),
        ),
        tuned(SvtAv1, svt_t(vb(Some(4), Some(8), Some(VarianceCurve::LowMediumContrast)))),
        tuned(SvtAv1, |v| v.tune = Some(Tune::SvtAv1 { metric: SvtAv1Tune::MsSsim })),
        // The film grain tune works in a bit rate mode.
        tuned(SvtAv1, |v| {
            v.rate = Some(RateControl::Bitrate { bits_per_second: 4_000_000 });
            v.tune = Some(Tune::SvtAv1 { metric: SvtAv1Tune::FilmGrain });
        }),
        tuned(SvtAv1, svt_t(SvtAv1Tuning { quant_matrices: Some(qm(15, 15, None)), ..Default::default() })),
        svt_with(
            Some(SvtAv1Tune::FilmGrain),
            BitDepth::Ten,
            None,
            SvtAv1Tuning { ten_bit_decisions: true, qp_scale_compress_hundredths: Some(200), ..Default::default() },
        ),
        svt_with(Some(SvtAv1Tune::Ssim), BitDepth::Source, None, SvtAv1Tuning { sharpness: Some(3), ..Default::default() }),
        // Only the MS-SSIM tune (and IQ, not offered) overrides these: the
        // visual quality, film grain and alternative SSIM paths keep them.
        svt_with(
            Some(SvtAv1Tune::VisualQuality),
            BitDepth::Source,
            None,
            SvtAv1Tuning {
                sharpness: Some(2),
                variance_boost: Some(VarianceBoost { strength: Some(1), octile: Some(4), curve: Some(VarianceCurve::Default) }),
                quant_matrices: Some(qm(4, 12, None)),
                ..Default::default()
            },
        ),
        svt_with(
            Some(SvtAv1Tune::FilmGrain),
            BitDepth::Source,
            None,
            SvtAv1Tuning {
                sharpness: Some(2),
                variance_boost: Some(VarianceBoost { strength: Some(2), octile: None, curve: Some(VarianceCurve::LowMediumContrast) }),
                quant_matrices: Some(qm(6, 10, None)),
                ..Default::default()
            },
        ),
        svt_with(
            Some(SvtAv1Tune::Ssim),
            BitDepth::Source,
            None,
            SvtAv1Tuning {
                alt_ssim: true,
                sharpness: Some(1),
                variance_boost: Some(VarianceBoost { strength: Some(3), octile: None, curve: None }),
                ..Default::default()
            },
        ),
        svt_with(Some(SvtAv1Tune::MsSsim), BitDepth::Source, None, vb(None, Some(6), None)),
    ];
    for (i, spec) in edges.iter().enumerate() {
        assert!(linux(spec).is_ok(), "edge {i}: {spec:?}");
    }
}

/// A tuning field a newer core adds is skipped by this build, so the
/// fields list keeps it off workers that do not name it; a newer kind or
/// value decodes to `Unknown` and is refused.
#[test]
fn tuning_names_its_fields_and_round_trips_through_json() {
    let t = SvtAv1Tuning { ac_bias_tenths: Some(10), noise_norm: Some(2), ..Default::default() };
    let spec = tuned(VideoEncoder::SvtAv1, |v| {
        v.tune = Some(Tune::SvtAv1 { metric: SvtAv1Tune::MsSsim });
        svt(t)(v);
    });
    assert_eq!(spec.fields_used(), vec![fields::MS_SSIM_TUNE, fields::AC_BIAS, fields::NOISE_NORM]);
    assert!(linux(&spec).is_ok());
    let json = serde_json::to_string(&spec).unwrap();
    assert!(json.contains(r#""tuning":{"kind":"svt_av1","ac_bias_tenths":10,"noise_norm":2}"#), "{json}");
    assert_eq!(serde_json::from_str::<PassSpec>(&json).unwrap(), spec);

    // Every SVT-AV1-HDR setting names its own field; a new value of an
    // older field (the PQ curve, chroma levels) does too.
    let t = SvtAv1Tuning {
        variance_boost: Some(VarianceBoost { strength: None, octile: None, curve: Some(VarianceCurve::Pq) }),
        quant_matrices: Some(qm(6, 10, Some(QmLevels { min: 8, max: 12 }))),
        qp_scale_compress_hundredths: Some(100),
        noise_norm: Some(1),
        sharp_tx: Some(true),
        tx_bias: Some(TxBias::Off),
        complex_hvs: Some(true),
        ten_bit_decisions: true,
        temporal_filter: Some(TemporalFilter::On),
        tf_strength: Some(1),
        kf_tf_strength: Some(1),
        qm_psnr: Some(true),
        noise_adaptive_filtering: Some(NoiseAdaptiveFiltering::CdefOnly),
        cdef_scaling: Some(12),
        restoration_off: true,
        luminance_qp_bias: Some(10),
        max_tx_32: true,
        noise: Some(noise(10, None, false, None)),
        ..Default::default()
    };
    let spec = svt_with(None, BitDepth::Ten, None, t);
    let want = [
        fields::BIT_DEPTH,
        fields::VARIANCE_BOOST,
        fields::QUANT_MATRICES,
        fields::PQ_VARIANCE_CURVE,
        fields::CHROMA_QUANT_MATRICES,
        fields::QP_SCALE_COMPRESS,
        fields::NOISE_NORM,
        fields::SHARP_TX,
        fields::TX_BIAS,
        fields::COMPLEX_HVS,
        fields::TEN_BIT_DECISIONS,
        fields::TEMPORAL_FILTER,
        fields::TF_STRENGTH,
        fields::KF_TF_STRENGTH,
        fields::QM_PSNR,
        fields::NOISE_ADAPTIVE_FILTERING,
        fields::CDEF_SCALING,
        fields::RESTORATION_OFF,
        fields::LUMINANCE_QP_BIAS,
        fields::MAX_TX_32,
        fields::NOISE_SYNTHESIS,
    ];
    assert_eq!(spec.fields_used(), want);
    assert!(want.iter().all(|f| fields::ALL.contains(f)));
    let json = serde_json::to_string(&spec).unwrap();
    assert_eq!(serde_json::from_str::<PassSpec>(&json).unwrap(), spec);
    let grain = svt_with(Some(SvtAv1Tune::FilmGrain), BitDepth::Source, None, SvtAv1Tuning { cdef_off: false, ..Default::default() });
    assert_eq!(grain.fields_used(), vec![fields::FILM_GRAIN_TUNE]);
    let alt = svt_with(Some(SvtAv1Tune::Ssim), BitDepth::Source, None, SvtAv1Tuning { alt_ssim: true, ..Default::default() });
    assert_eq!(alt.fields_used(), vec![fields::ALT_SSIM]);
    let off = tuned(VideoEncoder::SvtAv1, svt(SvtAv1Tuning { cdef_off: true, ..Default::default() }));
    assert_eq!(off.fields_used(), vec![fields::CDEF_OFF]);
    let film = serde_json::from_str::<Tune>(r#"{"kind":"svt_av1","metric":"film_grain"}"#).unwrap();
    assert_eq!(film, Tune::SvtAv1 { metric: SvtAv1Tune::FilmGrain });

    let x = X265Tuning {
        psy_rd_hundredths: Some(100),
        psy_rdoq_hundredths: Some(100),
        aq_mode: Some(X265AqMode::AutoVariance),
        aq_strength_hundredths: Some(100),
        deblock: Some(Deblock { tc: 0, beta: 0 }),
        bframes: Some(4),
    };
    let spec = tuned(VideoEncoder::X265, |v| {
        v.preset = Some(Preset::X265 { speed: X265Speed::Slower });
        x265(x)(v);
    });
    assert_eq!(spec.fields_used(), vec![fields::PSY_RD, fields::PSY_RDOQ, fields::AQ_MODE, fields::AQ_STRENGTH, fields::DEBLOCK, fields::BFRAMES]);
    assert_eq!(spec.fields_unread(&[fields::PSY_RD, fields::AQ_MODE]), vec![fields::PSY_RDOQ, fields::AQ_STRENGTH, fields::DEBLOCK, fields::BFRAMES]);
    let json = serde_json::to_string(&spec).unwrap();
    assert_eq!(serde_json::from_str::<PassSpec>(&json).unwrap(), spec);

    // A newer core's kind, curve, aq mode or field.
    let newer = |tuning: &str| {
        let mut v = serde_json::to_value(tuned(VideoEncoder::SvtAv1, |_| {})).unwrap();
        v["video"]["tuning"] = serde_json::from_str(tuning).unwrap();
        serde_json::from_value::<PassSpec>(v).unwrap()
    };
    let kind = newer(r#"{"kind":"vvenc","x":1}"#);
    assert_eq!(kind.video.as_ref().unwrap().tuning, Some(Tuning::Unknown));
    assert_eq!(linux(&kind).unwrap_err().code, codes::ENCODER_PARAMS);
    let curve = newer(r#"{"kind":"svt_av1","variance_boost":{"curve":"still_picture"}}"#);
    assert_eq!(linux(&curve).unwrap_err().code, codes::ENCODER_PARAMS);
    let field = newer(r#"{"kind":"svt_av1","sharpness":1,"future_knob":10}"#);
    assert_eq!(params_of(&field, "-svtav1-params"), Ok(vec!["sharpness=1".into()]));
    let mut aq = serde_json::to_value(tuned(VideoEncoder::X265, |_| {})).unwrap();
    aq["video"]["tuning"] = serde_json::json!({"kind": "x265", "aq_mode": "newer"});
    let aq = serde_json::from_value::<PassSpec>(aq).unwrap();
    assert_eq!(linux(&aq).unwrap_err().code, codes::ENCODER_PARAMS);
    let tune = serde_json::from_str::<Tune>(r#"{"kind":"svt_av1","metric":"vmaf"}"#).unwrap();
    assert_eq!(tune, Tune::SvtAv1 { metric: SvtAv1Tune::Unknown });
}

#[test]
fn a_rate_cap_is_written_in_each_encoders_rate_control() {
    let settings = |v: VideoEncode| {
        let c = linux(&pass(SourceFormat::Matroska, 0, Some(v), vec![])).unwrap();
        let from = c.argv.iter().position(|a| a == "-c:v").unwrap();
        let to = c.argv.iter().position(|a| a == "-avoid_negative_ts").unwrap();
        c.argv[from..to].to_vec()
    };
    let crf = |value| Some(RateControl::Crf { value });
    let capped = |encoder, rate, max_kbps, buffer_kbits| VideoEncode { rate, cap: Some(RateCap { max_kbps, buffer_kbits }), ..video(encoder) };
    // x265 keeps the cap as its VBV.
    assert_eq!(
        settings(capped(VideoEncoder::X265, crf(20), 12_000, Some(24_000))),
        ["-c:v", "libx265", "-crf", "20", "-maxrate", "12000k", "-bufsize", "24000k"]
    );
    // SVT-AV1: a capped CRF.
    assert_eq!(settings(capped(VideoEncoder::SvtAv1, crf(30), 8_000, None)), ["-c:v", "libsvtav1", "-crf", "30", "-maxrate", "8000k"]);
    // libaom: the target rate is the ceiling in constrained quality mode.
    assert_eq!(settings(capped(VideoEncoder::Aom, crf(32), 6_000, Some(12_000))), ["-c:v", "libaom-av1", "-crf", "32", "-b:v", "6000k", "-bufsize", "12000k"]);
    assert_eq!(
        settings(capped(VideoEncoder::HevcNvenc, Some(RateControl::Cq { value: 24 }), 20_000, None)),
        ["-c:v", "hevc_nvenc", "-cq", "24", "-maxrate", "20000k", "-rc-lookahead", "32", "-spatial-aq", "1"]
    );
}

#[test]
fn an_odd_picture_is_cropped_to_an_even_size_before_x265() {
    let v = VideoEncode {
        rate: Some(RateControl::Crf { value: 20 }),
        bit_depth: BitDepth::Ten,
        trim_us: Some(4_000_003),
        crop_even: true,
        ..video(VideoEncoder::X265)
    };
    let spec = pass(SourceFormat::Matroska, 0, Some(v.clone()), vec![]);
    let c = linux(&spec).unwrap();
    let vf = c.argv.iter().position(|a| a == "-vf").unwrap();
    assert_eq!(c.argv[vf..vf + 4], ["-vf", "trim=start=4.000003,crop=w=floor(iw/2)*2:h=floor(ih/2)*2:x=0:y=0,format=pix_fmts=yuv420p10le", "-c:v", "libx265"]);
    assert!(spec.fields_used().contains(&fields::CROP_EVEN));
    // Without it, no crop.
    let plain = pass(SourceFormat::Matroska, 0, Some(VideoEncode { crop_even: false, ..v.clone() }), vec![]);
    assert!(!linux(&plain).unwrap().argv.iter().any(|a| a.contains("crop=")));
    assert!(!plain.fields_used().contains(&fields::CROP_EVEN));
    // A build whose listing lacks the filter refuses the pass with a code.
    let fewer = listing(&["crop"]);
    let r = run_with(&spec, RELEASES[1], Os::Linux, Filters::Listed(&fewer)).unwrap_err();
    assert_eq!((r.code, r.filter.as_deref()), (codes::FILTER, Some("crop")));
    // Frames on a device cannot be cropped in memory.
    let hw = pass(SourceFormat::Matroska, 0, Some(VideoEncode { crop_even: true, ..video(VideoEncoder::HevcVaapi) }), vec![]);
    assert_eq!(linux(&hw).map_err(|e| e.code), Err(codes::ENCODER_PARAMS));
}

#[test]
fn a_scaled_picture_is_resized_after_the_trim_and_before_the_format_conversion() {
    let v = VideoEncode {
        rate: Some(RateControl::Crf { value: 20 }),
        bit_depth: BitDepth::Ten,
        trim_us: Some(4_000_003),
        scale: Some(Scale { width: 1920, height: 1080 }),
        ..video(VideoEncoder::X265)
    };
    let spec = pass(SourceFormat::Matroska, 0, Some(v.clone()), vec![]);
    let c = linux(&spec).unwrap();
    let vf = c.argv.iter().position(|a| a == "-vf").unwrap();
    assert_eq!(c.argv[vf..vf + 4], ["-vf", "trim=start=4.000003,scale=w=1920:h=1080:flags=lanczos,format=pix_fmts=yuv420p10le", "-c:v", "libx265"]);
    assert!(spec.fields_used().contains(&fields::SCALE));
    // Without it, no scale and no field.
    let plain = pass(SourceFormat::Matroska, 0, Some(VideoEncode { scale: None, ..v.clone() }), vec![]);
    assert!(!linux(&plain).unwrap().argv.iter().any(|a| a.contains("scale=")));
    assert!(!plain.fields_used().contains(&fields::SCALE));
    // A first pass, with no trim: the scale leads the chain.
    let first = pass(SourceFormat::Matroska, 0, Some(VideoEncode { trim_us: None, scale: Some(Scale { width: 1280, height: 534 }), ..v.clone() }), vec![]);
    let c = linux(&first).unwrap();
    let vf = c.argv.iter().position(|a| a == "-vf").unwrap();
    assert_eq!(c.argv[vf + 1], "scale=w=1280:h=534:flags=lanczos,format=pix_fmts=yuv420p10le");
    // A build whose listing lacks the filter refuses the pass with a code.
    let fewer = listing(&["scale"]);
    let r = run_with(&spec, RELEASES[1], Os::Linux, Filters::Listed(&fewer)).unwrap_err();
    assert_eq!((r.code, r.filter.as_deref()), (codes::FILTER, Some("scale")));
}

#[test]
fn a_hardware_encoder_is_given_the_picture_scaled_in_memory_before_its_upload() {
    let v = VideoEncode { scale: Some(Scale { width: 1280, height: 720 }), ..video(VideoEncoder::HevcVaapi) };
    let c = linux(&pass(SourceFormat::Matroska, 0, Some(v), vec![])).unwrap();
    let vf = c.argv.iter().position(|a| a == "-vf").unwrap();
    assert_eq!(c.argv[vf + 1], "scale=w=1280:h=720:flags=lanczos,format=pix_fmts=nv12|p010le,hwupload");
    // Frames left on the decoder's device are not scaled in memory.
    let on_device = VideoEncode { scale: Some(Scale { width: 1280, height: 720 }), decode: hw(None), ..video(VideoEncoder::HevcVaapi) };
    assert_eq!(linux(&pass(SourceFormat::Matroska, 0, Some(on_device), vec![])).map_err(|e| e.code), Err(codes::ENCODER_PARAMS));
}

#[test]
fn a_scale_to_an_odd_empty_or_oversized_picture_is_refused() {
    for (width, height) in [(1279, 720), (1280, 721), (0, 720), (1280, 0), (MAX_SCALE_SIDE + 2, 720), (1280, MAX_SCALE_SIDE + 2)] {
        let v = VideoEncode { scale: Some(Scale { width, height }), ..video(VideoEncoder::X265) };
        assert_eq!(linux(&pass(SourceFormat::Matroska, 0, Some(v), vec![])).map_err(|e| e.code), Err(codes::BOUNDS), "{width}x{height}");
    }
    let largest = VideoEncode { scale: Some(Scale { width: MAX_SCALE_SIDE, height: MAX_SCALE_SIDE }), ..video(VideoEncoder::X265) };
    assert!(linux(&pass(SourceFormat::Matroska, 0, Some(largest), vec![])).is_ok());
}

#[test]
fn a_rate_cap_an_encoder_cannot_keep_is_refused() {
    let crf = |value| Some(RateControl::Crf { value });
    let capped = |encoder, rate, max_kbps, buffer_kbits| {
        pass(SourceFormat::Matroska, 0, Some(VideoEncode { rate, cap: Some(RateCap { max_kbps, buffer_kbits }), ..video(encoder) }), vec![])
    };
    let cases = [
        (capped(VideoEncoder::X265, crf(20), 0, Some(1)), codes::BOUNDS),
        (capped(VideoEncoder::X265, crf(20), MAX_RATE_CAP_KBPS + 1, Some(1)), codes::BOUNDS),
        (capped(VideoEncoder::X265, crf(20), 1_000, Some(MAX_RATE_BUFFER_KBITS + 1)), codes::BOUNDS),
        (capped(VideoEncoder::X265, crf(20), 1_000, None), codes::ENCODER_PARAMS),
        (capped(VideoEncoder::SvtAv1, crf(30), 1_000, Some(2_000)), codes::ENCODER_PARAMS),
        (capped(VideoEncoder::SvtAv1, None, 1_000, None), codes::ENCODER_PARAMS),
        (capped(VideoEncoder::Aom, Some(RateControl::Bitrate { bits_per_second: 500_000 }), 1_000, None), codes::ENCODER_PARAMS),
        (capped(VideoEncoder::HevcVaapi, None, 1_000, None), codes::ENCODER_PARAMS),
        (capped(VideoEncoder::HevcNvenc, Some(RateControl::Bitrate { bits_per_second: 1_000_001 }), 1_000, None), codes::ENCODER_PARAMS),
    ];
    for (i, (spec, code)) in cases.iter().enumerate() {
        assert_eq!(linux(spec).map_err(|e| e.code), Err(*code), "case {i}: {spec:?}");
    }
    // The edges translate.
    assert!(linux(&capped(VideoEncoder::X265, crf(20), MAX_RATE_CAP_KBPS, Some(MAX_RATE_BUFFER_KBITS))).is_ok());
    assert!(linux(&capped(VideoEncoder::HevcNvenc, Some(RateControl::Bitrate { bits_per_second: 1_000_000 }), 1_000, None)).is_ok());
}

/// The arguments before the input's demuxer (`-f`) after the fixed prefix,
/// and the video filter chain, of a pass's argv.
fn frame_path(c: &Command) -> (Vec<String>, Option<String>) {
    let from = c.argv.iter().position(|a| a == "-noaccurate_seek").unwrap() + 1;
    let to = c.argv.iter().position(|a| a == "-f").unwrap();
    let vf = c.argv.iter().position(|a| a == "-vf").map(|i| c.argv[i + 1].clone());
    (c.argv[from..to].iter().filter(|a| *a != "-noautorotate").cloned().collect(), vf)
}

fn depth(encoder: VideoEncoder, decode: Decode, bit_depth: BitDepth) -> PassSpec {
    // 8 bits needs a picture the pass states is SDR.
    let colour = (bit_depth == BitDepth::Eight).then_some(Colour { transfer: Some(Transfer::Bt709), ..Colour::default() });
    pass(SourceFormat::Matroska, 0, Some(VideoEncode { decode, bit_depth, colour, ..video(encoder) }), vec![copy(1, None)])
}

/// Each encoder at each bit depth, decoding in software and in its own
/// family's hardware: the arguments that open devices and pick the decode
/// path, and the filter chain. Software encoders are offered every planar
/// chroma layout at the depth; hardware families convert to P010 on their
/// device (VAAPI, QSV, CUDA, D3D11), or take the decoder's frames in memory,
/// convert and upload them again (Vulkan by `hwupload`, VideoToolbox by its
/// encoder). VAAPI and Vulkan encoders take device frames only, so software
/// decode uploads to them at every depth.
#[test]
fn every_encoder_gets_its_bit_depth_in_its_familys_way() {
    use VideoEncoder::*;
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let accel = |name: &str, dev: bool, out: Option<&str>| {
        let mut v = s(&["-hwaccel", name]);
        if dev {
            v.extend(s(&["-hwaccel_device", DEVICE]));
        }
        if let Some(o) = out {
            v.extend(s(&["-hwaccel_output_format", o]));
        }
        v
    };
    let open =
        |kind: &str, dev: Option<&str>| s(&["-init_hw_device", &dev.map_or(format!("{kind}=tx"), |d| format!("{kind}=tx:{d}")), "-filter_hw_device", "tx"]);
    const SW_TEN: &str = "format=pix_fmts=yuv420p10le";
    // Eight bits needs a picture stated as SDR, which goes onto the frames.
    const SW_EIGHT: &str = "format=pix_fmts=yuv420p,setparams=color_trc=bt709";
    const SW_SOURCE: &str = "format=pix_fmts=yuv420p|yuv420p10le";
    const P010: &str = "format=pix_fmts=p010le";
    type Row = (VideoEncoder, Os, Decode, BitDepth, Vec<String>, Option<&'static str>);
    let mut rows: Vec<Row> = vec![];
    for e in [SvtAv1, Aom, X265] {
        rows.push((e, Os::Linux, Decode::Software, BitDepth::Source, vec![], Some(SW_SOURCE)));
        rows.push((e, Os::Linux, Decode::Software, BitDepth::Ten, vec![], Some(SW_TEN)));
        rows.push((e, Os::Linux, Decode::Software, BitDepth::Eight, vec![], Some(SW_EIGHT)));
    }
    for e in [Av1Vaapi, HevcVaapi] {
        rows.push((e, Os::Linux, hw(Some("gpu0")), BitDepth::Source, accel("vaapi", true, Some("vaapi")), None));
        rows.push((e, Os::Linux, hw(Some("gpu0")), BitDepth::Ten, accel("vaapi", true, Some("vaapi")), Some("scale_vaapi=format=p010le")));
        rows.push((e, Os::Linux, Decode::Software, BitDepth::Source, open("vaapi", None), Some("format=pix_fmts=nv12|p010le,hwupload")));
        rows.push((e, Os::Linux, Decode::Software, BitDepth::Ten, open("vaapi", None), Some("format=pix_fmts=p010le,hwupload")));
    }
    for e in [Av1Qsv, HevcQsv] {
        rows.push((e, Os::Linux, hw(Some("gpu0")), BitDepth::Source, accel("qsv", true, Some("qsv")), None));
        rows.push((e, Os::Linux, hw(Some("gpu0")), BitDepth::Ten, accel("qsv", true, Some("qsv")), Some("vpp_qsv=format=p010le")));
        rows.push((e, Os::Linux, Decode::Software, BitDepth::Source, vec![], None));
        rows.push((e, Os::Linux, Decode::Software, BitDepth::Ten, vec![], Some(P010)));
    }
    for e in [Av1Nvenc, HevcNvenc] {
        rows.push((e, Os::Linux, hw(None), BitDepth::Source, accel("cuda", false, Some("cuda")), None));
        rows.push((e, Os::Linux, hw(None), BitDepth::Ten, accel("cuda", false, Some("cuda")), Some("scale_cuda=format=p010le")));
        rows.push((e, Os::Windows, Decode::Software, BitDepth::Source, vec![], None));
        rows.push((e, Os::Windows, Decode::Software, BitDepth::Ten, vec![], Some(P010)));
    }
    rows.push((HevcVideotoolbox, Os::Macos, hw(None), BitDepth::Source, accel("videotoolbox", false, Some("videotoolbox_vld")), None));
    rows.push((HevcVideotoolbox, Os::Macos, hw(None), BitDepth::Ten, accel("videotoolbox", false, None), Some(P010)));
    rows.push((HevcVideotoolbox, Os::Macos, Decode::Software, BitDepth::Source, vec![], None));
    rows.push((HevcVideotoolbox, Os::Macos, Decode::Software, BitDepth::Ten, vec![], Some(P010)));
    for e in [Av1Vulkan, HevcVulkan] {
        rows.push((e, Os::Linux, hw(Some("gpu0")), BitDepth::Source, accel("vulkan", true, Some("vulkan")), None));
        let mut ten = open("vulkan", Some(DEVICE));
        ten.extend(s(&["-hwaccel", "vulkan", "-hwaccel_device", "tx"]));
        rows.push((e, Os::Linux, hw(Some("gpu0")), BitDepth::Ten, ten, Some("format=pix_fmts=p010le,hwupload")));
        let mut ten = open("vulkan", None);
        ten.extend(s(&["-hwaccel", "vulkan", "-hwaccel_device", "tx"]));
        rows.push((e, Os::Windows, hw(None), BitDepth::Ten, ten, Some("format=pix_fmts=p010le,hwupload")));
        rows.push((e, Os::Linux, Decode::Software, BitDepth::Source, open("vulkan", None), Some("format=pix_fmts=nv12|p010le,hwupload")));
        rows.push((e, Os::Linux, Decode::Software, BitDepth::Ten, open("vulkan", None), Some("format=pix_fmts=p010le,hwupload")));
    }
    for e in [Av1Amf, HevcAmf] {
        rows.push((e, Os::Windows, hw(None), BitDepth::Source, accel("d3d11va", false, Some("d3d11")), None));
        rows.push((e, Os::Windows, hw(None), BitDepth::Ten, accel("d3d11va", false, Some("d3d11")), Some("scale_d3d11=format=p010le")));
        rows.push((e, Os::Linux, Decode::Software, BitDepth::Source, vec![], None));
        rows.push((e, Os::Linux, Decode::Software, BitDepth::Ten, vec![], Some(P010)));
    }
    // H.264 is 8 bits: the source's depth is converted to it.
    const NV12: &str = "format=pix_fmts=nv12";
    rows.push((X264, Os::Linux, Decode::Software, BitDepth::Source, vec![], Some("format=pix_fmts=yuv420p")));
    rows.push((X264, Os::Linux, Decode::Software, BitDepth::Eight, vec![], Some(SW_EIGHT)));
    rows.push((H264Vaapi, Os::Linux, hw(Some("gpu0")), BitDepth::Source, accel("vaapi", true, Some("vaapi")), Some("scale_vaapi=format=nv12")));
    rows.push((H264Vaapi, Os::Linux, Decode::Software, BitDepth::Source, open("vaapi", None), Some("format=pix_fmts=nv12,hwupload")));
    rows.push((H264Qsv, Os::Linux, hw(Some("gpu0")), BitDepth::Source, accel("qsv", true, Some("qsv")), Some("vpp_qsv=format=nv12")));
    rows.push((H264Qsv, Os::Linux, Decode::Software, BitDepth::Source, vec![], Some(NV12)));
    rows.push((H264Nvenc, Os::Linux, hw(None), BitDepth::Source, accel("cuda", false, Some("cuda")), Some("scale_cuda=format=nv12")));
    rows.push((H264Nvenc, Os::Windows, Decode::Software, BitDepth::Source, vec![], Some(NV12)));
    rows.push((H264Videotoolbox, Os::Macos, hw(None), BitDepth::Source, accel("videotoolbox", false, None), Some(NV12)));
    rows.push((H264Videotoolbox, Os::Macos, Decode::Software, BitDepth::Source, vec![], Some(NV12)));
    let mut vk = open("vulkan", Some(DEVICE));
    vk.extend(s(&["-hwaccel", "vulkan", "-hwaccel_device", "tx"]));
    rows.push((H264Vulkan, Os::Linux, hw(Some("gpu0")), BitDepth::Source, vk, Some("format=pix_fmts=nv12,hwupload")));
    rows.push((H264Vulkan, Os::Linux, Decode::Software, BitDepth::Source, open("vulkan", None), Some("format=pix_fmts=nv12,hwupload")));
    rows.push((H264Amf, Os::Windows, hw(None), BitDepth::Source, accel("d3d11va", false, Some("d3d11")), Some("scale_d3d11=format=nv12")));
    rows.push((H264Amf, Os::Linux, Decode::Software, BitDepth::Source, vec![], Some(NV12)));
    for e in VideoEncoder::ALL {
        let h264 = e.codec() == Some(Codec::H264);
        for d in [BitDepth::Source, BitDepth::Ten].into_iter().filter(|d| !h264 || *d == BitDepth::Source) {
            assert!(rows.iter().any(|r| r.0 == e && r.2 == Decode::Software && r.3 == d), "{e:?} {d:?} in software decode");
            assert!(e.is_software() || rows.iter().any(|r| r.0 == e && r.2 != Decode::Software && r.3 == d), "{e:?} {d:?} in hardware decode");
        }
    }
    for (e, os, decode, bit_depth, pre, vf) in rows {
        for release in RELEASES {
            let c = run(&depth(e, decode.clone(), bit_depth), release, os).unwrap_or_else(|r| panic!("{e:?} {decode:?} {bit_depth:?} {os:?}: {r:?}"));
            assert_eq!(frame_path(&c), (pre.clone(), vf.map(String::from)), "{e:?} {decode:?} {bit_depth:?} {os:?}");
            // The source depth leaves a hardware encoder's argv as it was,
            // apart from the upload VAAPI and Vulkan encoders need from
            // software decode.
            if bit_depth == BitDepth::Source
                && !e.is_software()
                && e.codec() != Some(Codec::H264)
                && !(decode == Decode::Software && matches!(e.family(), Some(HwFamily::Vaapi | HwFamily::Vulkan)))
            {
                assert!(!c.argv.iter().any(|a| a.contains("format=") || a.contains("hw_device")), "{e:?}: {:?}", c.argv);
            }
        }
    }
}

/// Hardware decode at 10 bits in each family that has a device-side
/// converter, with the converter listed, not listed, and with the listing
/// not known: without it the decoder hands its frames over in memory, they
/// are converted there and go to the encoder in memory (QSV, NVENC, AMF) or
/// are uploaded again (VAAPI).
#[test]
fn a_device_converter_is_used_only_when_the_build_lists_it() {
    use VideoEncoder::*;
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    // (encoder, OS, decode, converter, arguments before the input with it
    // and without it, chain without it)
    type Row = (VideoEncoder, Os, Decode, &'static str, Vec<String>, Vec<String>, &'static str);
    let rows: Vec<Row> = vec![
        (
            HevcVaapi,
            Os::Linux,
            hw(Some("gpu0")),
            "scale_vaapi",
            s(&["-hwaccel", "vaapi", "-hwaccel_device", DEVICE, "-hwaccel_output_format", "vaapi"]),
            s(&["-init_hw_device", &format!("vaapi=tx:{DEVICE}"), "-filter_hw_device", "tx", "-hwaccel", "vaapi", "-hwaccel_device", "tx"]),
            "format=pix_fmts=p010le,hwupload",
        ),
        (
            HevcQsv,
            Os::Linux,
            hw(Some("gpu0")),
            "vpp_qsv",
            s(&["-hwaccel", "qsv", "-hwaccel_device", DEVICE, "-hwaccel_output_format", "qsv"]),
            s(&["-hwaccel", "qsv", "-hwaccel_device", DEVICE]),
            "format=pix_fmts=p010le",
        ),
        (
            HevcNvenc,
            Os::Linux,
            hw(None),
            "scale_cuda",
            s(&["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"]),
            s(&["-hwaccel", "cuda"]),
            "format=pix_fmts=p010le",
        ),
        (
            Av1Nvenc,
            Os::Windows,
            hw(None),
            "scale_cuda",
            s(&["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"]),
            s(&["-hwaccel", "cuda"]),
            "format=pix_fmts=p010le",
        ),
        (
            HevcAmf,
            Os::Windows,
            hw(None),
            "scale_d3d11",
            s(&["-hwaccel", "d3d11va", "-hwaccel_output_format", "d3d11"]),
            s(&["-hwaccel", "d3d11va"]),
            "format=pix_fmts=p010le",
        ),
    ];
    for (e, os, decode, converter, with, without, chain) in rows {
        let spec = depth(e, decode, BitDepth::Ten);
        for release in RELEASES {
            let all = listing(&[]);
            let c = run_with(&spec, release, os, Filters::Listed(&all)).unwrap();
            assert_eq!(frame_path(&c), (with.clone(), Some(format!("{converter}=format=p010le"))), "{e:?} with {converter}");
            let some = listing(&[converter]);
            let c = run_with(&spec, release, os, Filters::Listed(&some)).unwrap();
            assert_eq!(frame_path(&c), (without.clone(), Some(chain.to_string())), "{e:?} without {converter}");
            let c = run_with(&spec, release, os, Filters::Unknown).unwrap();
            assert_eq!(frame_path(&c), (without.clone(), Some(chain.to_string())), "{e:?} with the listing not known");
        }
    }
}

/// A filter the pass needs that the build does not list refuses the pass
/// with its name; a build that lists them, or one whose listing is not
/// known, writes it.
#[test]
fn a_filter_the_build_does_not_list_is_refused_by_name() {
    use VideoEncoder::*;
    let opus = SideTrack::Opus {
        stream: 2,
        channels: 2,
        bits_per_second: 128_000,
        resume: Some(GRID),
        trim_samples: Some(10),
        preroll_packets: 0,
        stream_id: None,
        title: Default::default(),
        default: Default::default(),
    };
    let mut trimmed = depth(X265, Decode::Software, BitDepth::Ten);
    trimmed.video.as_mut().unwrap().trim_us = Some(1_000_000);
    trimmed.tracks.push(opus);
    let cases: Vec<(PassSpec, Os, &str)> = vec![
        (trimmed.clone(), Os::Linux, "trim"),
        (trimmed.clone(), Os::Linux, "format"),
        (trimmed.clone(), Os::Linux, "asetpts"),
        (trimmed.clone(), Os::Linux, "atrim"),
        (trimmed.clone(), Os::Linux, "aresample"),
        (trimmed, Os::Linux, "aformat"),
        // A software encoder at the source's depth is still held to 4:2:0.
        (depth(X265, Decode::Software, BitDepth::Source), Os::Linux, "format"),
        // The upload VAAPI and Vulkan encoders need from software decode.
        (depth(HevcVaapi, Decode::Software, BitDepth::Source), Os::Linux, "hwupload"),
        (depth(HevcVulkan, Decode::Software, BitDepth::Ten), Os::Linux, "hwupload"),
        // And the one a VAAPI pass falls back to without its converter.
        (depth(HevcVaapi, hw(Some("gpu0")), BitDepth::Ten), Os::Linux, "hwupload"),
        (depth(HevcNvenc, hw(None), BitDepth::Ten), Os::Linux, "format"),
    ];
    for (spec, os, name) in cases {
        let fewer = listing(&[name, "scale_vaapi", "scale_cuda"]);
        let r = run_with(&spec, RELEASES[1], os, Filters::Listed(&fewer)).unwrap_err();
        assert_eq!((r.code, r.filter.as_deref()), (codes::FILTER, Some(name)), "{name}: {}", r.detail);
        assert!(run_with(&spec, RELEASES[1], os, Filters::Unknown).is_ok(), "{name}");
        let all = listing(&[]);
        assert!(run_with(&spec, RELEASES[1], os, Filters::Listed(&all)).is_ok(), "{name}");
    }
    // A pass that uses no filter needs none.
    let plain = pass(SourceFormat::Matroska, 0, None, vec![copy(1, None)]);
    assert!(run_with(&plain, RELEASES[1], Os::Linux, Filters::Listed(&[])).is_ok());
}

/// The whole argv of a trimmed Vulkan pass decoding on a proven device at 10
/// bits: the decoder and the upload share the device the pass opens, the
/// trim comes before the conversion, and logs show the device id.
#[test]
fn a_vulkan_pass_at_ten_bits_opens_one_device_for_decode_and_upload() {
    let mut spec = depth(VideoEncoder::HevcVulkan, hw(Some("gpu0")), BitDepth::Ten);
    spec.video.as_mut().unwrap().trim_us = Some(4_000_003);
    let c = linux(&spec).unwrap();
    let want = [
        "-nostdin",
        "-n",
        "-loglevel",
        "level+info",
        "-progress",
        "pipe:2",
        "-copyts",
        "-noaccurate_seek",
        "-init_hw_device",
        "vulkan=tx:/dev/dri/renderD128",
        "-filter_hw_device",
        "tx",
        "-hwaccel",
        "vulkan",
        "-hwaccel_device",
        "tx",
        "-noautorotate",
        "-f",
        "matroska",
        "-protocol_whitelist",
        "http,tcp",
        "-i",
        URL,
        "-map",
        "0:V:0",
        "-an",
        "-sn",
        "-dn",
        "-fps_mode",
        "passthrough",
        "-enc_time_base:v",
        "demux",
        "-vf",
        "trim=start=4.000003,format=pix_fmts=p010le,hwupload",
        "-c:v",
        "hevc_vulkan",
        "-avoid_negative_ts",
        "disabled",
        "-f",
        "segment",
        "-segment_times",
        "999999",
        "-segment_start_number",
        "0",
        "-segment_format",
        "matroska",
        "-segment_list",
        "v.csv",
        "-segment_list_type",
        "csv",
        "v%04d.mkv",
        "-map",
        "0:1",
        "-c:0",
        "copy",
        "-disposition:0",
        "+0",
        "-strict",
        "experimental",
        "-avoid_negative_ts",
        "disabled",
        "-max_interleave_delta",
        "10000000",
        "-f",
        "matroska",
        "pipe:1",
    ];
    assert_eq!(c.argv, want);
    let shown: Vec<String> = want.iter().map(|a| a.replace(URL, "<source>").replace(DEVICE, "gpu0")).collect();
    assert_eq!(c.shown, shown);
    // A device the worker did not prove is refused before anything opens.
    let mut other = spec.clone();
    other.video.as_mut().unwrap().decode = hw(Some("gpu1"));
    assert_eq!(linux(&other).unwrap_err().code, codes::DEVICE);
}

/// 8 bits only from software encoders and only of a picture the pass states
/// is SDR; a depth a newer core sends decodes and is refused.
#[test]
fn eight_bits_is_refused_where_it_could_be_wrong() {
    use VideoEncoder::*;
    for e in VideoEncoder::ALL.into_iter().filter(|e| !e.is_software() && e.codec() != Some(Codec::H264)) {
        assert_eq!(linux(&depth(e, Decode::Software, BitDepth::Eight)).unwrap_err().code, codes::BIT_DEPTH, "{e:?}");
    }
    let eight = |e: VideoEncoder, colour: Option<Colour>, hdr: Option<Hdr>| {
        let mut s = depth(e, Decode::Software, BitDepth::Eight);
        let v = s.video.as_mut().unwrap();
        v.colour = colour;
        v.hdr = hdr;
        linux(&s).map(|_| ()).map_err(|r| r.code)
    };
    let sdr = Some(Colour { transfer: Some(Transfer::Bt709), ..Colour::default() });
    for e in [SvtAv1, Aom, X265] {
        assert_eq!(eight(e, sdr, None), Ok(()), "{e:?}");
        assert_eq!(eight(e, None, None), Err(codes::BIT_DEPTH), "{e:?}: no transfer stated");
        assert_eq!(eight(e, Some(Colour { primaries: Some(Primaries::Bt709), ..Colour::default() }), None), Err(codes::BIT_DEPTH), "{e:?}");
        for t in [Transfer::Smpte2084, Transfer::AribStdB67] {
            assert_eq!(eight(e, Some(Colour { transfer: Some(t), ..Colour::default() }), None), Err(codes::BIT_DEPTH), "{e:?} {t:?}");
        }
    }
    assert_eq!(eight(X265, sdr, Some(Hdr::default())), Err(codes::BIT_DEPTH), "HDR metadata");
    let newer: PassSpec = serde_json::from_str(r#"{"source":{"format":"matroska"},"video":{"encoder":"x265","bit_depth":"twelve"}}"#).unwrap();
    assert_eq!(newer.video.as_ref().unwrap().bit_depth, BitDepth::Unknown);
    assert_eq!(linux(&newer).unwrap_err().code, codes::BIT_DEPTH);
    let older: PassSpec = serde_json::from_str(r#"{"source":{"format":"matroska"},"video":{"encoder":"x265"}}"#).unwrap();
    assert_eq!(older.video.unwrap().bit_depth, BitDepth::Source, "an older core's pass keeps the source depth");
    let ten = serde_json::to_string(&depth(X265, Decode::Software, BitDepth::Ten)).unwrap();
    assert!(ten.contains(r#""bit_depth":"ten""#), "{ten}");
}

/// Attachments follow the side tracks in the side stream, copied; a pass
/// without them is written as before, and one with no side tracks is
/// refused.
#[test]
fn a_cut_interval_forces_key_frames_and_cuts_counted_from_the_first_frame() {
    let mut v = video(VideoEncoder::X265);
    v.cut_every_us = Some(150_000_337);
    v.trim_us = Some(150_042_999);
    v.first_segment = 1;
    let s = pass(SourceFormat::Matroska, 14_900, Some(v.clone()), vec![copy(1, None)]);
    let c = linux(&s).unwrap();
    let at = |o: &str| c.argv.iter().position(|a| a == o).map(|i| c.argv[i + 1].clone());
    assert_eq!(at("-force_key_frames").as_deref(), Some("expr:gte(t,n_forced*150.000337)"), "{:?}", c.argv);
    assert_eq!(at("-segment_time").as_deref(), Some("150.000337"));
    assert_eq!(at("-segment_times"), None);
    assert_eq!(at("-segment_start_number").as_deref(), Some("1"));
    assert!(s.fields_used().contains(&fields::CUT_EVERY));
    assert!(!pass(SourceFormat::Matroska, 0, Some(video(VideoEncoder::X265)), vec![]).fields_used().contains(&fields::CUT_EVERY));

    for bad in [Some(999_999), Some(MAX_TIME_US)] {
        let mut w = v.clone();
        w.cut_every_us = bad;
        assert_eq!(linux(&pass(SourceFormat::Matroska, 0, Some(w), vec![])).unwrap_err().code, codes::BOUNDS);
    }
    let mut both = v.clone();
    both.key_frames_us = vec![1_000_000];
    assert_eq!(linux(&pass(SourceFormat::Matroska, 0, Some(both), vec![])).unwrap_err().code, codes::BOUNDS);
    let json = serde_json::to_string(&pass(SourceFormat::Matroska, 0, Some(video(VideoEncoder::X265)), vec![copy(1, None)])).unwrap();
    assert!(!json.contains("cut_every_us"), "{json}");
}

#[test]
fn attachments_follow_the_side_tracks() {
    let opus = SideTrack::Opus {
        stream: 2,
        channels: 2,
        bits_per_second: 128_000,
        resume: None,
        trim_samples: None,
        preroll_packets: 0,
        stream_id: None,
        title: Default::default(),
        default: Default::default(),
    };
    let mut s = pass(SourceFormat::Matroska, 0, Some(video(VideoEncoder::X265)), vec![copy(1, None), opus]);
    let plain = linux(&s).unwrap();
    assert!(!plain.attachments);
    s.attachments = true;
    let c = linux(&s).unwrap();
    assert!(c.attachments && c.stdout);
    let side = c.argv.iter().position(|a| a == "0:t?").unwrap() - 1;
    assert_eq!(&c.argv[side - 4..side + 5], ["-map", "0:1", "-map", "0:2", "-map", "0:t?", "-c:t", "copy", "-c:0"], "{:?}", c.argv);
    // Everything else is as the pass without attachments writes it.
    let mut without: Vec<String> = c.argv.clone();
    without.drain(side..side + 4);
    assert_eq!(without, plain.argv);
    for release in RELEASES {
        for os in OSES {
            let Ok(c) = run(&s, release, os) else { continue };
            assert!(c.argv.windows(2).any(|w| w == ["-map", "0:t?"]), "{release:?} {os:?}");
        }
    }

    s.tracks.clear();
    assert_eq!(linux(&s).unwrap_err().code, codes::BOUNDS);

    let older: PassSpec = serde_json::from_str(r#"{"source":{"format":"matroska"},"tracks":[{"kind":"copy","stream":1}]}"#).unwrap();
    assert!(!older.attachments, "an older core's pass carries none");
    let json = serde_json::to_string(&pass(SourceFormat::Matroska, 0, None, vec![copy(1, None)])).unwrap();
    assert!(!json.contains("attachments"), "a pass without attachments encodes as before: {json}");
    let mut with = pass(SourceFormat::Matroska, 0, None, vec![copy(1, None)]);
    with.attachments = true;
    assert!(serde_json::to_string(&with).unwrap().contains(r#""attachments":true"#));
}

fn on_build(spec: &PassSpec, fork: Option<ForkLevel>) -> Result<Command, Refusal> {
    let d = devices();
    let all = listing(&[]);
    translate(
        spec,
        &Dialect::for_build(Some(RELEASES[1]), Os::Linux).unwrap(),
        &PassContext { input: Input::Link(URL), devices: &d, filters: Filters::Listed(&all), decoders: Default::default(), encoders: Default::default(), fork },
    )
}

/// Cover pictures follow the side tracks (and the attachments) as copied
/// attached-picture streams, only on Scryer's build at fix level 2; a pass
/// without them is written as before, and one with no side tracks is
/// refused.
#[test]
fn covers_follow_the_side_tracks_on_scryers_build_only() {
    let mut s = pass(SourceFormat::Mov, 0, Some(video(VideoEncoder::X265)), vec![copy(1, None)]);
    let plain = on_build(&s, Some(ForkLevel(2))).unwrap();
    assert!(!plain.attachments);
    assert_eq!(plain.argv, linux(&s).unwrap().argv, "the fork level alone changes nothing");
    s.covers = true;
    let c = on_build(&s, Some(ForkLevel(2))).unwrap();
    assert!(c.attachments && c.stdout, "the side stream's attachments are counted");
    let at = c.argv.iter().position(|a| a == "0:disp:attached_pic?").unwrap() - 1;
    assert_eq!(&c.argv[at - 2..at + 6], ["-map", "0:1", "-map", "0:disp:attached_pic?", "-c:v", "copy", "-c:0", "copy"], "{:?}", c.argv);
    let mut without = c.argv.clone();
    without.drain(at..at + 4);
    assert_eq!(without, plain.argv);
    assert_eq!(on_build(&s, Some(ForkLevel(3))).unwrap().argv, c.argv);

    // With attachments too, the covers come after `0:t?`.
    s.attachments = true;
    let both = on_build(&s, Some(ForkLevel(2))).unwrap();
    let t = both.argv.iter().position(|a| a == "0:t?").unwrap() - 1;
    assert_eq!(&both.argv[t..t + 8], ["-map", "0:t?", "-c:t", "copy", "-map", "0:disp:attached_pic?", "-c:v", "copy"], "{:?}", both.argv);
    s.attachments = false;

    for fork in [None, Some(ForkLevel(1))] {
        assert_eq!(on_build(&s, fork).unwrap_err().code, codes::FFMPEG_BUILD, "{fork:?}");
    }
    s.tracks.clear();
    assert_eq!(on_build(&s, Some(ForkLevel(2))).unwrap_err().code, codes::BOUNDS);

    let older: PassSpec = serde_json::from_str(r#"{"source":{"format":"mov"},"tracks":[{"kind":"copy","stream":1}]}"#).unwrap();
    assert!(!older.covers, "an older core's pass carries none");
    let json = serde_json::to_string(&pass(SourceFormat::Mov, 0, None, vec![copy(1, None)])).unwrap();
    assert!(!json.contains("covers"), "a pass without covers encodes as before: {json}");
    let mut with = pass(SourceFormat::Mov, 0, None, vec![copy(1, None)]);
    with.covers = true;
    assert!(serde_json::to_string(&with).unwrap().contains(r#""covers":true"#));
}

/// hevc_videotoolbox takes the source's HDR metadata only on Scryer's build
/// at fix level 2. It reads the metadata from the decoded frames, so the
/// pass's values write no option and the argv is the one without them.
#[test]
fn videotoolbox_hdr_needs_scryers_build_and_writes_no_option() {
    let hdr = Hdr {
        mastering: Some(MasteringDisplay {
            red: [34_000, 16_000],
            green: [13_250, 34_500],
            blue: [7_500, 3_000],
            white: [15_635, 16_450],
            max_luminance: 10_000_000,
            min_luminance: 50,
        }),
        content_light: Some(ContentLight { max_cll: 1000, max_fall: 400 }),
    };
    let os_mac = |spec: &PassSpec, fork| {
        let d = devices();
        let all = listing(&[]);
        translate(
            spec,
            &Dialect::for_build(Some(RELEASES[1]), Os::Macos).unwrap(),
            &PassContext {
                input: Input::Link(URL),
                devices: &d,
                filters: Filters::Listed(&all),
                decoders: Default::default(),
                encoders: Default::default(),
                fork,
            },
        )
    };
    let plain = pass(SourceFormat::Matroska, 0, Some(video(VideoEncoder::HevcVideotoolbox)), vec![copy(1, None)]);
    let with = pass(SourceFormat::Matroska, 0, Some(VideoEncode { hdr: Some(hdr), ..video(VideoEncoder::HevcVideotoolbox) }), vec![copy(1, None)]);
    for fork in [None, Some(ForkLevel(1))] {
        assert_eq!(os_mac(&with, fork).unwrap_err().code, codes::FFMPEG_BUILD, "{fork:?}");
        assert!(os_mac(&plain, fork).is_ok(), "{fork:?}: no HDR, no build needed");
    }
    assert_eq!(os_mac(&with, Some(ForkLevel(2))).unwrap().argv, os_mac(&plain, Some(ForkLevel(2))).unwrap().argv);
    assert_eq!(os_mac(&plain, Some(ForkLevel(2))).unwrap().argv, os_mac(&plain, None).unwrap().argv);
}

#[test]
fn only_an_h264_pass_names_an_h264_encoder() {
    let mut specs: Vec<PassSpec> = CASES.map(case).into();
    for e in VideoEncoder::ALL.into_iter().filter(|e| e.codec() != Some(Codec::H264)) {
        specs.push(pass(SourceFormat::Matroska, 0, Some(video(e)), vec![copy(1, None)]));
    }
    for release in RELEASES {
        for os in OSES {
            for s in &specs {
                if let Ok(c) = run(s, release, os) {
                    assert!(!c.argv.iter().any(|a| a.contains("264")), "{:?}", c.argv);
                }
            }
        }
    }
}

/// Where the translator cannot write the pass as meant, it refuses with a
/// code.
#[test]
fn passes_that_cannot_be_written_are_refused_with_a_code() {
    use VideoEncoder::*;
    let x265 = |f: fn(&mut VideoEncode)| {
        let mut v = video(X265);
        f(&mut v);
        pass(SourceFormat::Matroska, 0, Some(v), vec![])
    };
    let enc = |e: VideoEncoder, f: fn(&mut VideoEncode)| {
        let mut v = video(e);
        f(&mut v);
        pass(SourceFormat::Matroska, 0, Some(v), vec![])
    };
    let opus = |channels, bits_per_second, resume| {
        pass(
            SourceFormat::Matroska,
            0,
            None,
            vec![SideTrack::Opus {
                stream: 1,
                channels,
                bits_per_second,
                resume,
                trim_samples: None,
                preroll_packets: 0,
                stream_id: None,
                title: Default::default(),
                default: Default::default(),
            }],
        )
    };
    let cases: Vec<(PassSpec, &str)> = vec![
        (pass(SourceFormat::Unknown, 0, None, vec![copy(0, None)]), codes::FORMAT),
        (pass(SourceFormat::Matroska, 0, None, vec![]), codes::BOUNDS),
        (enc(Unknown, |_| {}), codes::ENCODER),
        (x265(|v| v.decode = Decode::Unknown), codes::SPEC),
        (x265(|v| v.decode = hw(None)), codes::ENCODER_PARAMS),
        (x265(|v| v.rate = Some(RateControl::Crf { value: 52 })), codes::ENCODER_PARAMS),
        (enc(SvtAv1, |v| v.rate = Some(RateControl::Crf { value: 64 })), codes::ENCODER_PARAMS),
        (enc(HevcVaapi, |v| v.rate = Some(RateControl::Crf { value: 20 })), codes::ENCODER_PARAMS),
        (x265(|v| v.rate = Some(RateControl::Cq { value: 20 })), codes::ENCODER_PARAMS),
        (enc(HevcNvenc, |v| v.rate = Some(RateControl::Cq { value: 64 })), codes::ENCODER_PARAMS),
        (x265(|v| v.rate = Some(RateControl::Bitrate { bits_per_second: 0 })), codes::ENCODER_PARAMS),
        (x265(|v| v.rate = Some(RateControl::Unknown)), codes::ENCODER_PARAMS),
        (x265(|v| v.preset = Some(Preset::SvtAv1 { level: 4 })), codes::ENCODER_PARAMS),
        (enc(SvtAv1, |v| v.preset = Some(Preset::SvtAv1 { level: 14 })), codes::ENCODER_PARAMS),
        (enc(Aom, |v| v.preset = Some(Preset::Aom { cpu_used: 9 })), codes::ENCODER_PARAMS),
        (enc(HevcNvenc, |v| v.preset = Some(Preset::Nvenc { level: 0 })), codes::ENCODER_PARAMS),
        (x265(|v| v.preset = Some(Preset::X265 { speed: X265Speed::Unknown })), codes::ENCODER_PARAMS),
        (x265(|v| v.tune = Some(Tune::SvtAv1 { metric: SvtAv1Tune::Psnr })), codes::ENCODER_PARAMS),
        (x265(|v| v.film_grain = Some(4)), codes::ENCODER_PARAMS),
        (enc(SvtAv1, |v| v.film_grain = Some(51)), codes::ENCODER_PARAMS),
        (x265(|v| v.colour = Some(Colour { range: Some(Range::Unknown), ..Colour::default() })), codes::ENCODER_PARAMS),
        (enc(HevcVaapi, |v| v.hdr = Some(Hdr::default())), codes::ENCODER_PARAMS),
        (
            x265(|v| {
                v.hdr = Some(Hdr {
                    mastering: Some(MasteringDisplay { red: [0; 2], green: [0; 2], blue: [0; 2], white: [0; 2], max_luminance: 50, min_luminance: 50 }),
                    content_light: None,
                })
            }),
            codes::ENCODER_PARAMS,
        ),
        (x265(|v| v.trim_us = Some(MAX_TIME_US)), codes::BOUNDS),
        (x265(|v| v.key_frames_us = vec![2, 2]), codes::BOUNDS),
        (x265(|v| v.cuts_us = vec![3, 1]), codes::BOUNDS),
        (x265(|v| v.cuts_us = vec![MAX_TIME_US]), codes::BOUNDS),
        (x265(|v| v.first_segment = MAX_SEGMENTS), codes::BOUNDS),
        (
            x265(|v| {
                v.first_segment = MAX_SEGMENTS - 2;
                v.cuts_us = vec![1, 2];
            }),
            codes::BOUNDS,
        ),
        (enc(HevcVaapi, |v| v.decode = hw(Some("gpu1"))), codes::DEVICE),
        (opus(0, 160_000, None), codes::ENCODER_PARAMS),
        (opus(9, 160_000, None), codes::ENCODER_PARAMS),
        (opus(2, 5_999, None), codes::ENCODER_PARAMS),
        (opus(2, 510_001, None), codes::ENCODER_PARAMS),
        (opus(2, 160_000, Some(ResumeGrid { spacing: 0, ..GRID })), codes::BOUNDS),
        (opus(2, 160_000, Some(ResumeGrid { frame: 0, ..GRID })), codes::BOUNDS),
        (pass(SourceFormat::Matroska, 0, None, vec![SideTrack::Unknown]), codes::SPEC),
    ];
    for (i, (spec, code)) in cases.iter().enumerate() {
        assert_eq!(linux(spec).map_err(|e| e.code), Err(*code), "case {i}: {spec:?}");
    }
    // The edges themselves translate.
    let edge = x265(|v| {
        v.first_segment = MAX_SEGMENTS - 3;
        v.cuts_us = vec![1, MAX_TIME_US - 1];
        v.trim_us = Some(MAX_TIME_US - 1);
    });
    assert!(linux(&edge).is_ok());
    assert!(linux(&opus(8, 510_000, Some(GRID))).is_ok() && linux(&opus(1, 6_000, None)).is_ok());
}

#[test]
fn passes_round_trip_through_json() {
    for name in CASES {
        let s = case(name);
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<PassSpec>(&json).unwrap(), s, "{json}");
    }
}

/// A kind a newer core sends decodes to `Unknown`, so the pass is refused
/// with a code instead of failing to decode.
#[test]
fn kinds_a_newer_core_sends_decode_and_are_refused() {
    let decode = |j: &str| serde_json::from_str::<PassSpec>(j).unwrap_or_else(|e| panic!("{j}: {e}"));
    let video = |inner: &str| format!(r#"{{"source":{{"format":"matroska"}},"video":{{"encoder":"x265",{inner}}}}}"#);
    for (json, code) in [
        (r#"{"source":{"format":"webm"},"tracks":[{"kind":"copy","stream":0}]}"#.to_string(), codes::FORMAT),
        (r#"{"source":{"format":"matroska"},"video":{"encoder":"libx264"}}"#.to_string(), codes::ENCODER),
        (video(r#""decode":{"kind":"opencl"}"#), codes::SPEC),
        (video(r#""rate":{"kind":"vbr","value":3}"#), codes::ENCODER_PARAMS),
        (video(r#""preset":{"kind":"rav1e","speed":4}"#), codes::ENCODER_PARAMS),
        (video(r#""tune":{"kind":"x265","tune":"cinema"}"#), codes::ENCODER_PARAMS),
        (video(r#""colour":{"primaries":"p3"}"#), codes::ENCODER_PARAMS),
        (r#"{"source":{"format":"matroska"},"tracks":[{"kind":"burn_in","stream":2}]}"#.to_string(), codes::SPEC),
    ] {
        assert_eq!(linux(&decode(&json)).unwrap_err().code, code, "{json}");
    }
    let minimal = decode(r#"{"source":{"format":"mov"},"video":{"encoder":"hevc_vaapi","decode":{"kind":"hardware"}}}"#);
    assert_eq!(minimal.video.unwrap().decode, Decode::Hardware { device: None });
}

/// The video map names the stream the spec names, or else the first video
/// stream that is not an attached picture; a spec without the field (an
/// older core's) decodes to the second, and a spec with none writes none.
#[test]
fn the_video_map_skips_attached_pictures() {
    let map = |c: &Command| c.argv.windows(2).find(|w| w[0] == "-map").map(|w| w[1].clone()).unwrap();
    let named = pass(SourceFormat::Mov, 0, Some(VideoEncode { stream: Some(3), ..video(VideoEncoder::X265) }), vec![copy(1, None)]);
    assert_eq!(map(&linux(&named).unwrap()), "0:3");
    let first = pass(SourceFormat::Mov, 0, Some(video(VideoEncoder::X265)), vec![copy(1, None)]);
    assert_eq!(map(&linux(&first).unwrap()), "0:V:0");
    let json = serde_json::to_string(&first).unwrap();
    assert!(!json.contains("\"stream\":null"), "{json}");
    let older: PassSpec = serde_json::from_str(r#"{"source":{"format":"mov"},"video":{"encoder":"x265"}}"#).unwrap();
    assert_eq!(older.video.unwrap().stream, None);
    assert!(serde_json::to_string(&named).unwrap().contains("\"stream\":3"));
}

/// A copy of `stream` with its gap fields set by `f`.
fn copy_with(stream: u32, f: impl FnOnce(&mut Option<u32>, &mut Option<Subtitle>, &mut Title, &mut DefaultFlag)) -> SideTrack {
    let mut t = SideTrack::copy(stream);
    if let SideTrack::Copy { stream_id, subtitle, title, default, .. } = &mut t {
        f(stream_id, subtitle, title, default);
    }
    t
}

fn sub(stream: u32, codec: SubtitleCodec, action: SubtitleAction) -> SideTrack {
    copy_with(stream, |_, s, _, _| *s = Some(Subtitle { codec, action }))
}

fn with_codecs(spec: &PassSpec, decoders: Codecs, encoders: Codecs) -> Result<Command, Refusal> {
    let d = devices();
    let dialect = Dialect::for_build(Some(RELEASES[1]), Os::Linux).unwrap();
    // On a build that converts LPCM.
    let fork = Some(ForkLevel::LPCM_TO_FLAC);
    translate(spec, &dialect, &PassContext { input: Input::Link(URL), devices: &d, filters: Filters::Unknown, decoders, encoders, fork })
}

/// A stream named by its id maps as `0:i:<id>` in MP4/MOV and MPEG-TS, for
/// the video and the side tracks, and wins over the index; every other
/// source refuses it with the id named.
#[test]
fn streams_named_by_id_map_by_id_where_the_demuxer_sets_one() {
    for format in [SourceFormat::Mov, SourceFormat::Mpegts] {
        let spec = pass(
            format,
            0,
            Some(VideoEncode { stream: Some(0), stream_id: Some(1), ..video(VideoEncoder::X265) }),
            vec![copy_with(9, |id, _, _, _| *id = Some(258)), copy(2, None)],
        );
        let c = linux(&spec).unwrap();
        let maps: Vec<&str> = c.argv.windows(2).filter(|w| w[0] == "-map").map(|w| w[1].as_str()).collect();
        assert_eq!(maps, ["0:i:1", "0:i:258", "0:2"], "{format:?}");
    }
    for format in SourceFormat::ALL.into_iter().filter(|f| !f.addressable_by_id()) {
        let spec = pass(format, 0, None, vec![copy(1, None), copy_with(1, |id, _, _, _| *id = Some(3))]);
        let r = linux(&spec).unwrap_err();
        assert_eq!((r.code, r.stream), (codes::STREAM_ID, Some(3)), "{format:?}");
        let spec = pass(format, 0, Some(VideoEncode { stream_id: Some(5), ..video(VideoEncoder::X265) }), vec![]);
        assert_eq!(linux(&spec).unwrap_err().stream, Some(5), "{format:?}");
    }
}

/// A subtitle copy is refused unless Matroska holds the codec; a
/// conversion to SRT writes `-c:<i> subrip`, and is refused unless the
/// codec reads as text and this ffmpeg lists its decoder and the subrip
/// encoder.
#[test]
fn subtitles_are_copied_when_matroska_holds_them_and_converted_when_the_build_lists_the_codecs() {
    use SubtitleAction::{Copy, Srt};
    use SubtitleCodec::*;
    for codec in [Subrip, Ass, Webvtt, Text, DvdSubtitle, HdmvPgsSubtitle, HdmvTextSubtitle, DvbSubtitle, AribCaption] {
        let c = linux(&pass(SourceFormat::Mov, 0, None, vec![copy(1, None), sub(2, codec, Copy)])).unwrap();
        assert!(c.argv.windows(2).any(|w| w == ["-c:1", "copy"]), "{codec:?}");
    }
    for codec in [MovText, Ttml, DvbTeletext, Eia608, Unknown] {
        let r = linux(&pass(SourceFormat::Mov, 0, None, vec![copy(1, None), sub(2, codec, Copy)])).unwrap_err();
        assert_eq!((r.code, r.stream), (codes::SUBTITLE, Some(2)), "{codec:?}");
    }
    for codec in [Ttml, DvdSubtitle, HdmvPgsSubtitle, HdmvTextSubtitle, DvbSubtitle, AribCaption, Unknown] {
        let r = linux(&pass(SourceFormat::Mov, 0, None, vec![sub(2, codec, Srt)])).unwrap_err();
        assert_eq!(r.code, codes::SUBTITLE, "{codec:?}");
    }
    let r = linux(&pass(SourceFormat::Mov, 0, None, vec![sub(2, Subrip, SubtitleAction::Unknown)])).unwrap_err();
    assert_eq!(r.code, codes::SUBTITLE);

    let decoders = ["mov_text", "cc_dec", "aac"].map(String::from);
    let encoders = ["subrip", "srt", "libopus"].map(String::from);
    for (codec, decoder) in [(MovText, "mov_text"), (Eia608, "cc_dec")] {
        let spec = pass(SourceFormat::Mov, 0, None, vec![copy(1, None), sub(2, codec, Srt)]);
        let c = with_codecs(&spec, Codecs::Listed(&decoders), Codecs::Listed(&encoders)).unwrap();
        let tail = ["-map", "0:1", "-map", "0:2", "-c:0", "copy", "-c:1", "subrip"].map(String::from);
        assert!(c.argv.windows(tail.len()).any(|w| w == tail), "{codec:?}: {:?}", c.argv);
        // A build without the decoder or the encoder, or whose listing was
        // not read, refuses it.
        let without: Vec<String> = decoders.iter().filter(|d| *d != decoder).cloned().collect();
        let only_srt = ["srt".to_string()];
        for (d, e) in [
            (Codecs::Listed(&without), Codecs::Listed(&encoders[..])),
            (Codecs::Listed(&decoders[..]), Codecs::Listed(&only_srt[..])),
            (Codecs::Unknown, Codecs::Listed(&encoders[..])),
            (Codecs::Listed(&decoders[..]), Codecs::Unknown),
        ] {
            let r = with_codecs(&spec, d, e).unwrap_err();
            assert_eq!((r.code, r.stream), (codes::SUBTITLE, Some(2)), "{codec:?} {d:?} {e:?}");
        }
    }
    // ffmpeg has no TTML decoder, and teletext needs libzvbi: no listing helps TTML.
    let spec = pass(SourceFormat::Mov, 0, None, vec![sub(2, Ttml, Srt)]);
    let ttml = ["ttml".to_string()];
    assert_eq!(with_codecs(&spec, Codecs::Listed(&ttml), Codecs::Listed(&encoders)).unwrap_err().code, codes::SUBTITLE);
}

/// A title is cleared or set, and the default flag turned off or on with
/// the relative disposition syntax, so forced and the other flags stay.
#[test]
fn titles_and_the_default_flag_are_written_per_side_track() {
    let opus = SideTrack::Opus {
        stream: 1,
        stream_id: None,
        channels: 2,
        bits_per_second: 128_000,
        resume: None,
        trim_samples: None,
        preroll_packets: 0,
        title: Title::Clear,
        default: DefaultFlag::Off,
    };
    let named = copy_with(1, |_, _, t, d| {
        *t = Title::Set { text: "Synthetic Stereo = 2.0, 'q'".into() };
        *d = DefaultFlag::On;
    });
    let c = linux(&pass(SourceFormat::Matroska, 0, None, vec![copy(2, None), opus, named])).unwrap();
    for want in
        [["-metadata:s:1", "title="], ["-disposition:1", "-default"], ["-metadata:s:2", "title=Synthetic Stereo = 2.0, 'q'"], ["-disposition:2", "+default"]]
    {
        assert!(c.argv.windows(2).any(|w| w == want), "{want:?} in {:?}", c.argv);
    }
    assert!(!c.argv.iter().any(|a| a == "-metadata:s:0" || a == "-disposition:0"), "a kept track writes nothing");

    for bad in [String::new(), "x".repeat(MAX_TITLE + 1), "a\nb".into(), "tab\there".into()] {
        let spec = pass(SourceFormat::Matroska, 0, None, vec![copy_with(4, |_, _, t, _| *t = Title::Set { text: bad.clone() })]);
        let r = linux(&spec).unwrap_err();
        assert_eq!((r.code, r.stream), (codes::TITLE, Some(4)), "{bad:?}");
    }
    let spec = pass(SourceFormat::Matroska, 0, None, vec![copy_with(4, |_, _, t, _| *t = Title::Set { text: "é".repeat(MAX_TITLE / 2) })]);
    assert!(linux(&spec).is_ok());
}

/// The new fields travel in JSON only when set, and an older pass decodes
/// with each at its default.
#[test]
fn the_side_track_fields_are_left_out_when_kept() {
    let plain = serde_json::to_string(&copy(1, None)).unwrap();
    assert_eq!(plain, r#"{"kind":"copy","stream":1,"drop_before":null}"#);
    let set = copy_with(1, |id, s, t, d| {
        *id = Some(3);
        *s = Some(Subtitle { codec: SubtitleCodec::MovText, action: SubtitleAction::Srt });
        *t = Title::Set { text: "Synthetic".into() };
        *d = DefaultFlag::Off;
    });
    let json = serde_json::to_string(&set).unwrap();
    assert!(json.contains(r#""stream_id":3"#) && json.contains(r#""subtitle":{"codec":"mov_text","action":"srt"}"#), "{json}");
    assert!(json.contains(r#""title":{"kind":"set","text":"Synthetic"}"#) && json.contains(r#""default":"off""#), "{json}");
    assert_eq!(serde_json::from_str::<SideTrack>(&json).unwrap(), set);
    let newer: SideTrack = serde_json::from_str(r#"{"kind":"copy","stream":1,"subtitle":{"codec":"hologram","action":"burn"}}"#).unwrap();
    let r = linux(&pass(SourceFormat::Matroska, 0, None, vec![newer])).unwrap_err();
    assert_eq!(r.code, codes::SUBTITLE);
}

/// Every pass with video keeps the stored orientation (`-noautorotate`,
/// once, before the input); a pass with only side tracks has no picture to
/// turn.
#[test]
fn a_pass_with_video_keeps_the_stored_orientation() {
    for encoder in [VideoEncoder::X265, VideoEncoder::SvtAv1] {
        let c = linux(&pass(SourceFormat::Mov, 0, Some(video(encoder)), vec![copy(1, None)])).unwrap();
        let at: Vec<usize> = c.argv.iter().enumerate().filter(|(_, a)| *a == "-noautorotate").map(|(i, _)| i).collect();
        let input = c.argv.iter().position(|a| a == "-i").unwrap();
        assert!(at.len() == 1 && at[0] < input, "{:?}", c.argv);
    }
    let c = linux(&pass(SourceFormat::Mov, 0, None, vec![copy(1, None)])).unwrap();
    assert!(!c.argv.iter().any(|a| a == "-noautorotate"));
}

/// A probe bound goes before the input as `-analyzeduration` and
/// `-probesize`, and joins the fields the worker must name; out-of-range
/// bounds are refused.
#[test]
fn a_probe_bound_is_written_before_the_input() {
    let mut spec = pass(SourceFormat::Mpegts, 0, None, vec![copy(1, None)]);
    let plain = linux(&spec).unwrap();
    assert!(!plain.argv.iter().any(|a| a == "-analyzeduration" || a == "-probesize"));
    spec.source.as_mut().unwrap().probe = Some(Probe { duration_us: 30_000_000, bytes: 50_000_000 });
    let c = linux(&spec).unwrap();
    let want = ["-analyzeduration", "30000000", "-probesize", "50000000", "-f", "mpegts"].map(String::from);
    assert!(c.argv.windows(want.len()).any(|w| w == want), "{:?}", c.argv);
    assert_eq!(spec.fields_used(), [scryer_transcode_command::fields::PROBE]);
    for bad in [
        Probe { duration_us: 0, bytes: 1 << 20 },
        Probe { duration_us: MAX_PROBE_US + 1, bytes: 1 << 20 },
        Probe { duration_us: 1, bytes: MIN_PROBE_BYTES - 1 },
        Probe { duration_us: 1, bytes: MAX_PROBE_BYTES + 1 },
    ] {
        spec.source.as_mut().unwrap().probe = Some(bad);
        assert_eq!(linux(&spec).unwrap_err().code, codes::BOUNDS, "{bad:?}");
    }
    let json = serde_json::to_string(&Source { format: SourceFormat::Mpegts, seek_cs: 0, probe: None, video_codec: None }).unwrap();
    assert_eq!(json, r#"{"format":"mpegts","seek_cs":0}"#);
}

/// Every Opus count gets its Vorbis layout by name, and above two channels
/// mapping family 1, which places five and seven channels correctly.
#[test]
fn opus_tracks_name_the_vorbis_layout() {
    let opus = |channels| SideTrack::Opus {
        stream: 1,
        stream_id: None,
        channels,
        bits_per_second: 384_000,
        resume: None,
        trim_samples: None,
        preroll_packets: 0,
        title: Title::Keep,
        default: DefaultFlag::Keep,
    };
    let layouts = ["mono", "stereo", "3.0", "quad", "5.0", "5.1", "6.1", "7.1"];
    for (n, layout) in (1..=8u8).zip(layouts) {
        let c = linux(&pass(SourceFormat::Matroska, 0, None, vec![opus(n)])).unwrap();
        let chain = c.argv.windows(2).find(|w| w[0] == "-filter:0").map(|w| w[1].clone()).unwrap();
        assert!(chain.ends_with(&format!("aresample=async=1:min_hard_comp=0.02,aresample=sample_rate=48000,aformat=channel_layouts={layout}")), "{n}: {chain}");
        assert!(!c.argv.iter().any(|a| a.starts_with("-ac")), "{n}");
        let family = c.argv.windows(2).find(|w| w[0] == "-mapping_family:0").map(|w| w[1].as_str());
        assert_eq!(family, (n > 2).then_some("1"), "{n}");
    }
}

/// Every encoder takes its frames in the demuxer's time base, so frame times
/// pass through unrounded: in the default `1/frame rate`, two frames of a
/// mixed-rate or late-starting source can round to one tick.
#[test]
fn every_encoder_keeps_the_demuxers_time_base() {
    for encoder in VideoEncoder::ALL {
        let spec = pass(SourceFormat::Matroska, 0, Some(video(encoder)), vec![]);
        let c = OSES.iter().find_map(|os| run(&spec, RELEASES[0], *os).ok()).unwrap();
        let at = c.argv.iter().position(|a| a == "-fps_mode").unwrap();
        assert_eq!(&c.argv[at..at + 4], ["-fps_mode", "passthrough", "-enc_time_base:v", "demux"], "{encoder:?}");
    }
}

/// An Opus track keeps its source times: the first run starts where the
/// source track starts, a resumed run moves every frame by the one offset
/// that puts its first frame on the grid, and the resampler fills a gap
/// (or drops an overlap) over 20 ms so each sample plays at its source
/// time, leaving timestamp rounding alone. That resampler keeps the
/// source's rate, so a resumed run's cut is made on its exact times, before
/// the rate changes.
#[test]
fn an_opus_track_keeps_its_source_times_and_its_gaps() {
    let opus = |resume, trim_samples| SideTrack::Opus {
        stream: 1,
        stream_id: None,
        channels: 2,
        bits_per_second: 160_000,
        resume,
        trim_samples,
        preroll_packets: 0,
        title: Title::Keep,
        default: DefaultFlag::Keep,
    };
    let chain = |track| {
        let c = linux(&pass(SourceFormat::Matroska, 0, None, vec![track])).unwrap();
        c.argv.windows(2).find(|w| w[0] == "-filter:0").map(|w| w[1].clone()).unwrap()
    };
    let fill = "aresample=async=1:min_hard_comp=0.02";
    let rate = "aresample=sample_rate=48000";
    assert_eq!(chain(opus(None, None)), format!("{fill},{rate},aformat=channel_layouts=stereo"));
    assert_eq!(
        chain(opus(Some(GRID), Some(67200))),
        format!(
            "asetpts=expr=st(0\\,if(eq(N\\,0)\\,1536*round((PTS+S-1536-(-256))/1536)+(-256)+1536-S-PTS\\,ld(0)))+PTS,\
             {fill},atrim=start_pts=67200,{rate},aformat=channel_layouts=stereo"
        )
    );
}

#[test]
fn a_thread_bound_reaches_decode_filters_and_the_software_encoders_that_take_one() {
    let with = |encoder: VideoEncoder, threads: Option<u16>| {
        let mut p = pass(SourceFormat::Matroska, 0, Some(video(encoder)), vec![]);
        p.threads = threads;
        linux(&p)
    };
    let pair = |c: &Command, name: &str| c.argv.windows(2).filter(|w| w[0] == name).map(|w| w[1].clone()).collect::<Vec<_>>();
    let input = |c: &Command| c.argv.iter().position(|a| a == "-i").unwrap();

    for encoder in [VideoEncoder::X265, VideoEncoder::Aom, VideoEncoder::SvtAv1, VideoEncoder::HevcVaapi] {
        let unbound = with(encoder, None).unwrap();
        assert!(pair(&unbound, "-threads").is_empty() && pair(&unbound, "-filter_threads").is_empty(), "{encoder:?}");
        assert!(!unbound.argv.iter().any(|a| a.contains("pools=") || a.contains("lp=")), "{encoder:?}");

        let bound = with(encoder, Some(6)).unwrap();
        assert_eq!(pair(&bound, "-filter_threads"), vec!["6"], "{encoder:?}");
        let decode = bound.argv.iter().position(|a| a == "-threads").unwrap();
        assert!(decode < input(&bound), "the decoders' bound is an input option: {encoder:?}");
        let after_input = &bound.argv[input(&bound)..];
        let encoder_threads = after_input.windows(2).filter(|w| w[0] == "-threads").count();
        let x265 = pair(&bound, "-x265-params");
        let svt = pair(&bound, "-svtav1-params");
        match encoder {
            VideoEncoder::X265 => {
                assert_eq!(x265, vec!["pools=6:frame-threads=2"]);
                assert_eq!(encoder_threads, 0, "ffmpeg's wrapper would read it as frame threads");
            }
            VideoEncoder::Aom => assert_eq!(encoder_threads, 1),
            VideoEncoder::SvtAv1 => {
                assert_eq!(svt, vec!["lp=4"], "six cores are level 4");
                assert_eq!(encoder_threads, 0);
            }
            _ => {
                assert!(svt.is_empty(), "{encoder:?}");
                assert!(x265.is_empty(), "{encoder:?}");
                assert_eq!(encoder_threads, 0, "{encoder:?}");
            }
        }
    }

    // x265's own frame-thread rule for the bound, and HDR parameters kept beside it.
    for (n, frames) in [(1, 1), (4, 2), (8, 3), (16, 4), (31, 4), (32, 5), (MAX_THREADS, 5)] {
        let c = with(VideoEncoder::X265, Some(n)).unwrap();
        assert_eq!(pair(&c, "-x265-params"), vec![format!("pools={n}:frame-threads={frames}")]);
    }

    // SVT-AV1's own core-count rule, one case on each side of every boundary.
    for (n, level) in [(1, 1), (2, 2), (3, 3), (5, 3), (6, 4), (11, 4), (12, 5), (23, 5), (24, 6), (MAX_THREADS, 6)] {
        let c = with(VideoEncoder::SvtAv1, Some(n)).unwrap();
        assert_eq!(pair(&c, "-svtav1-params"), vec![format!("lp={level}")], "{n}");
    }

    for n in [0, MAX_THREADS + 1] {
        assert_eq!(with(VideoEncoder::X265, Some(n)).unwrap_err().code, codes::BOUNDS, "{n}");
    }
}

/// A remux pass over an MPEG-TS source, with the probe bound the core
/// gives such a source.
fn remux(tracks: Vec<SideTrack>) -> PassSpec {
    let mut spec = pass(SourceFormat::Mpegts, 0, None, tracks);
    spec.kind = PassKind::Remux;
    spec.source.as_mut().unwrap().probe = Some(Probe { duration_us: 600_000_000, bytes: MAX_PROBE_BYTES });
    spec
}

/// A plain copy of the stream with container id `id`.
fn by_id(id: u32) -> SideTrack {
    copy_with(0, |i, _, _, _| *i = Some(id))
}

fn lpcm(id: u32) -> SideTrack {
    SideTrack::Lpcm { stream_id: id, title: Title::Keep, default: DefaultFlag::Keep }
}

fn truehd(id: u32) -> SideTrack {
    SideTrack::Truehd { stream_id: id, title: Title::Keep, default: DefaultFlag::Keep }
}

/// The argv every remux pass of these tests starts with, up to its maps:
/// corrupt packets (the partial PES at a cut edge) are dropped and any
/// decode error fails the pass.
fn remux_head() -> Vec<String> {
    [
        "-nostdin",
        "-n",
        "-loglevel",
        "level+info",
        "-progress",
        "pipe:2",
        "-copyts",
        "-noaccurate_seek",
        "-analyzeduration",
        "600000000",
        "-probesize",
        "268435456",
        "-fflags",
        "+discardcorrupt",
        "-max_error_rate",
        "0",
        "-f",
        "mpegts",
        "-protocol_whitelist",
        "http,tcp",
        "-i",
        URL,
    ]
    .map(String::from)
    .into()
}

const REMUX_TAIL: [&str; 9] = ["-strict", "experimental", "-avoid_negative_ts", "disabled", "-max_interleave_delta", "10000000", "-f", "matroska", "pipe:1"];

/// Video, three audio streams and two PGS subtitles, each named by its
/// PID, are copied into one Matroska stream on standard output with their
/// own timestamps, without the source's chapters or global metadata, on
/// every release and OS.
#[test]
fn a_remux_pass_copies_every_stream_by_id_into_matroska() {
    let spec = remux(vec![
        by_id(0x1011),
        by_id(0x1100),
        by_id(0x1101),
        by_id(0x1102),
        sub(0, SubtitleCodec::HdmvPgsSubtitle, SubtitleAction::Copy),
        copy_with(0, |i, s, _, _| {
            *i = Some(0x1201);
            *s = Some(Subtitle { codec: SubtitleCodec::HdmvPgsSubtitle, action: SubtitleAction::Copy });
        }),
    ]);
    // `sub` names the stream by index; a remux names every stream by id.
    assert_eq!(linux(&spec).map_err(|e| (e.code, e.stream)), Err((codes::REMUX, Some(0))));
    let mut spec = spec;
    if let SideTrack::Copy { stream_id, .. } = &mut spec.tracks[4] {
        *stream_id = Some(0x1200);
    }
    let mut want = remux_head();
    for id in ["4113", "4352", "4353", "4354", "4608", "4609"] {
        want.extend(["-map".into(), format!("0:i:{id}")]);
    }
    want.extend(["-map_metadata:g", "-1", "-map_chapters", "-1"].map(String::from));
    for i in 0..6 {
        want.extend([format!("-c:{i}"), "copy".into()]);
    }
    want.extend(KEEP_FLAGS.map(String::from));
    want.extend(REMUX_TAIL.map(String::from));
    for release in RELEASES {
        for os in OSES {
            let c = run(&spec, release, os).unwrap_or_else(|e| panic!("{release} {os:?}: {e:?}"));
            assert_eq!(c.argv, want, "{release} {os:?}");
            assert!(c.stdout && c.segment_list.is_none() && !c.attachments);
            assert!(!c.argv.iter().any(|a| a.contains("264") || a.starts_with("-filter") || a.starts_with("-bsf") || a == "-noautorotate"));
        }
    }
    // A transcode pass with the same tracks carries what ffmpeg carries by
    // default: it writes no metadata or chapter option, and keeps ffmpeg's
    // own handling of corrupt packets and decode errors.
    let mut transcode = spec.clone();
    transcode.kind = PassKind::Transcode;
    let c = linux(&transcode).unwrap();
    assert!(!c.argv.iter().any(|a| a.starts_with("-map_metadata") || a == "-map_chapters"));
    assert!(!c.argv.iter().any(|a| a == "-fflags" || a == "-max_error_rate" || a == "-xerror"));
}

/// A remux copies each stream once, and no more streams than a source can
/// hold.
#[test]
fn a_remux_pass_of_too_many_or_repeated_streams_is_refused() {
    let most = u32::try_from(MAX_REMUX_TRACKS).unwrap();
    assert_eq!(remux((0..most).map(by_id).collect()).validate(), Ok(()));
    assert_eq!(remux((0..=most).map(by_id).collect()).validate().unwrap_err().code, codes::BOUNDS);
    let mut spec = remux((0..most).map(by_id).collect());
    *spec.tracks.last_mut().unwrap() = by_id(7);
    let refused = spec.validate().unwrap_err();
    assert_eq!((refused.code, refused.stream), (codes::REMUX, Some(7)));
}

/// An LPCM track is the one conversion: `flac`, between copies, and only
/// where this ffmpeg lists the `pcm_bluray` decoder and the `flac` encoder.
#[test]
fn a_remux_pass_turns_lpcm_into_flac_and_copies_the_rest() {
    let spec = remux(vec![by_id(0x1011), lpcm(0x1100), by_id(0x1101)]);
    let decoders = ["pcm_bluray", "ac3", "h264"].map(String::from);
    let encoders = ["flac", "libopus"].map(String::from);
    let c = with_codecs(&spec, Codecs::Listed(&decoders), Codecs::Listed(&encoders)).unwrap();
    let mut want = remux_head();
    want.extend(
        [
            "-map",
            "0:i:4113",
            "-map",
            "0:i:4352",
            "-map",
            "0:i:4353",
            "-map_metadata:g",
            "-1",
            "-map_chapters",
            "-1",
            "-c:0",
            "copy",
            "-c:1",
            "flac",
            "-c:2",
            "copy",
        ]
        .map(String::from),
    );
    want.extend(KEEP_FLAGS.map(String::from));
    want.extend(REMUX_TAIL.map(String::from));
    assert_eq!(c.argv, want);
    assert!(!c.argv.iter().any(|a| a.starts_with("-filter")), "no filter: ffmpeg converts the sample format itself");

    let no_decoder = ["ac3".to_string()];
    let no_encoder = ["libopus".to_string()];
    for (d, e) in [
        (Codecs::Listed(&no_decoder[..]), Codecs::Listed(&encoders[..])),
        (Codecs::Listed(&decoders[..]), Codecs::Listed(&no_encoder[..])),
        (Codecs::Unknown, Codecs::Listed(&encoders[..])),
        (Codecs::Listed(&decoders[..]), Codecs::Unknown),
    ] {
        let r = with_codecs(&spec, d, e).unwrap_err();
        assert_eq!((r.code, r.stream), (codes::AUDIO_CODEC, Some(0x1100)), "{d:?} {e:?}");
    }
}

/// A DVD title's video objects remux like a Blu-ray clip: the program
/// stream demuxer, each stream by the id ffmpeg gives it, and DVD LPCM to
/// FLAC where this ffmpeg lists `pcm_dvd` and `flac`. A program stream has
/// no TrueHD, and only a remux names its streams by id.
#[test]
fn a_remux_pass_reads_dvd_video_objects_as_a_program_stream() {
    let mut spec = remux(vec![by_id(0x1e0), by_id(0x80), lpcm(0xa0), by_id(0x88), by_id(0x20)]);
    spec.source.as_mut().unwrap().format = SourceFormat::Mpeg;
    spec.source.as_mut().unwrap().video_codec = Some(InputVideoCodec::Mpeg2video);
    let decoders = ["pcm_dvd", "ac3", "mpeg2video"].map(String::from);
    let encoders = ["flac"].map(String::from);
    let c = with_codecs(&spec, Codecs::Listed(&decoders), Codecs::Listed(&encoders)).unwrap();
    let mut want = remux_head();
    let format = want.iter().position(|a| a == "mpegts").unwrap();
    want[format] = "mpeg".into();
    // Its B-pictures have no PTS until the demuxer generates them.
    let flags = want.iter().position(|a| a == "+discardcorrupt").unwrap();
    want[flags] = "+discardcorrupt+genpts".into();
    // The IFO's codec, so the video is read without probing it.
    let input = want.iter().position(|a| a == "-protocol_whitelist").unwrap();
    want.splice(input..input, ["-c:v".to_string(), "mpeg2video".into()]);
    for id in ["480", "128", "160", "136", "32"] {
        want.extend(["-map".into(), format!("0:i:{id}")]);
    }
    want.extend(["-map_metadata:g", "-1", "-map_chapters", "-1"].map(String::from));
    for (i, codec) in ["copy", "copy", "flac", "copy", "copy"].into_iter().enumerate() {
        want.extend([format!("-c:{i}"), codec.into()]);
    }
    want.extend(KEEP_FLAGS.map(String::from));
    want.extend(REMUX_TAIL.map(String::from));
    assert_eq!(c.argv, want);
    // The Blu-ray decoder is not the one it needs.
    let bluray = ["pcm_bluray", "mpeg2video"].map(String::from);
    let r = with_codecs(&spec, Codecs::Listed(&bluray), Codecs::Listed(&encoders)).unwrap_err();
    assert_eq!((r.code, r.stream), (codes::AUDIO_CODEC, Some(0xa0)));
    // Its video decoder must be listed, and its listing read.
    let mpeg1 = ["pcm_dvd", "mpeg1video"].map(String::from);
    let r = with_codecs(&spec, Codecs::Listed(&mpeg1), Codecs::Listed(&encoders)).unwrap_err();
    assert_eq!(r.code, codes::VIDEO_DECODER);
    assert_eq!(with_codecs(&spec, Codecs::Unknown, Codecs::Listed(&encoders)).unwrap_err().code, codes::VIDEO_DECODER);
    let mut mpeg1_spec = spec.clone();
    mpeg1_spec.source.as_mut().unwrap().video_codec = Some(InputVideoCodec::Mpeg1video);
    let c = with_codecs(&mpeg1_spec, Codecs::Listed(&mpeg1), Codecs::Listed(&encoders)).unwrap();
    assert!(c.argv.windows(2).any(|w| w == ["-c:v", "mpeg1video"]));
    // Only a program stream names its video codec, and only these two.
    let mut ts = spec.clone();
    ts.source.as_mut().unwrap().format = SourceFormat::Mpegts;
    ts.tracks.clear();
    ts.tracks.push(by_id(0x1011));
    assert_eq!(ts.validate().unwrap_err().code, codes::FORMAT);
    let mut unknown = spec.clone();
    unknown.source.as_mut().unwrap().video_codec = Some(InputVideoCodec::Unknown);
    assert_eq!(unknown.validate().unwrap_err().code, codes::FORMAT);
    let read: Source = serde_json::from_str(r#"{"format":"mpeg","video_codec":"vc1"}"#).unwrap();
    assert_eq!(read.video_codec, Some(InputVideoCodec::Unknown));

    let mut truehd_spec = spec.clone();
    truehd_spec.tracks[1] = truehd(0x80);
    let r = with_codecs(&truehd_spec, Codecs::Listed(&decoders), Codecs::Listed(&encoders)).unwrap_err();
    assert_eq!((r.code, r.stream), (codes::REMUX, Some(0x80)));
    let mut transcode = spec.clone();
    transcode.kind = PassKind::Transcode;
    transcode.tracks.retain(|t| !matches!(t, SideTrack::Lpcm { .. }));
    assert_eq!(linux(&transcode).unwrap_err().code, codes::STREAM_ID);
    let mut other = spec;
    other.source.as_mut().unwrap().format = SourceFormat::Avi;
    other.source.as_mut().unwrap().video_codec = None;
    assert_eq!(linux(&other).unwrap_err().code, codes::REMUX);
}

/// A track with a title and a default flag.
fn labelled(mut t: SideTrack, text: &str, flag: DefaultFlag) -> SideTrack {
    if let SideTrack::Copy { title, default, .. } | SideTrack::Lpcm { title, default, .. } | SideTrack::Truehd { title, default, .. } = &mut t {
        *title = Title::Set { text: text.into() };
        *default = flag;
    }
    t
}

/// The remux argv for `body`, between the head and the tail.
fn remux_argv(body: &[&str]) -> Vec<String> {
    let mut want = remux_head();
    want.extend(body.iter().map(|a| a.to_string()));
    want.extend(REMUX_TAIL.map(String::from));
    want
}

/// A TrueHD stream is mapped by its PID, which also names the AC-3 core
/// ffmpeg's demuxer splits out of it, so the track gives two output
/// streams: the TrueHD, which takes the track's title and default flag,
/// then the core, copied with no title and no disposition. Every later
/// track's options name its output index, one higher per TrueHD before it,
/// and `track_outputs` gives the same layout.
#[test]
fn a_remux_pass_copies_truehd_and_its_core_and_shifts_later_tracks() {
    // TrueHD first.
    let spec = remux(vec![labelled(truehd(0x1100), "Synthetic Main", DefaultFlag::On), by_id(0x1011)]);
    assert_eq!(spec.track_outputs(), [0..2, 2..3]);
    let c = linux(&spec).unwrap();
    assert_eq!(
        c.argv,
        remux_argv(&[
            "-map",
            "0:i:4352",
            "-map",
            "0:i:4113",
            "-map_metadata:g",
            "-1",
            "-map_chapters",
            "-1",
            "-c:0",
            "copy",
            "-c:1",
            "copy",
            "-disposition:1",
            "0",
            "-metadata:s:0",
            "title=Synthetic Main",
            "-disposition:0",
            "+default",
            "-c:2",
            "copy",
        ])
    );
    assert!(!c.argv.iter().any(|a| a.starts_with("-0:")), "no negative map");

    // TrueHD in the middle, with an LPCM track after it: the FLAC encoder,
    // title and flag name the shifted index.
    let spec = remux(vec![by_id(0x1011), truehd(0x1100), labelled(lpcm(0x1101), "Synthetic Stereo", DefaultFlag::Off)]);
    assert_eq!(spec.track_outputs(), [0..1, 1..3, 3..4]);
    let decoders = ["pcm_bluray".to_string()];
    let encoders = ["flac".to_string()];
    let c = with_codecs(&spec, Codecs::Listed(&decoders), Codecs::Listed(&encoders)).unwrap();
    assert_eq!(
        c.argv,
        remux_argv(&[
            "-map",
            "0:i:4113",
            "-map",
            "0:i:4352",
            "-map",
            "0:i:4353",
            "-map_metadata:g",
            "-1",
            "-map_chapters",
            "-1",
            "-c:0",
            "copy",
            "-c:1",
            "copy",
            "-c:2",
            "copy",
            "-disposition:2",
            "0",
            "-c:3",
            "flac",
            "-metadata:s:3",
            "title=Synthetic Stereo",
            "-disposition:3",
            "-default",
        ])
    );

    // Two TrueHD tracks: two shifts.
    let spec = remux(vec![
        by_id(0x1011),
        labelled(truehd(0x1100), "Synthetic Main", DefaultFlag::On),
        labelled(by_id(0x1101), "Synthetic Commentary", DefaultFlag::Off),
        labelled(truehd(0x1102), "Synthetic Dub", DefaultFlag::Off),
        labelled(by_id(0x1200), "Synthetic Subtitles", DefaultFlag::On),
    ]);
    assert_eq!(spec.track_outputs(), [0..1, 1..3, 3..4, 4..6, 6..7]);
    let c = linux(&spec).unwrap();
    assert_eq!(
        c.argv,
        remux_argv(&[
            "-map",
            "0:i:4113",
            "-map",
            "0:i:4352",
            "-map",
            "0:i:4353",
            "-map",
            "0:i:4354",
            "-map",
            "0:i:4608",
            "-map_metadata:g",
            "-1",
            "-map_chapters",
            "-1",
            "-c:0",
            "copy",
            "-c:1",
            "copy",
            "-c:2",
            "copy",
            "-disposition:2",
            "0",
            "-metadata:s:1",
            "title=Synthetic Main",
            "-disposition:1",
            "+default",
            "-c:3",
            "copy",
            "-metadata:s:3",
            "title=Synthetic Commentary",
            "-disposition:3",
            "-default",
            "-c:4",
            "copy",
            "-c:5",
            "copy",
            "-disposition:5",
            "0",
            "-metadata:s:4",
            "title=Synthetic Dub",
            "-disposition:4",
            "-default",
            "-c:6",
            "copy",
            "-metadata:s:6",
            "title=Synthetic Subtitles",
            "-disposition:6",
            "+default",
        ])
    );
    // Only a TrueHD core goes without a title; no core is ever the default.
    for core in ["2", "5"] {
        assert!(!c.argv.contains(&format!("-metadata:s:{core}")));
        assert_eq!(c.argv.iter().filter(|a| **a == format!("-disposition:{core}")).count(), 1);
    }

    // Without a TrueHD track, every track gives one stream at its own index.
    for name in CASES {
        let spec = case(name);
        assert_eq!(spec.track_outputs(), (0..spec.tracks.len() as u32).map(|i| i..i + 1).collect::<Vec<_>>(), "{name}");
    }
}

/// What a copy cannot do is refused with the remux code, naming the stream
/// where one is at fault; LPCM and TrueHD tracks belong to remux passes.
#[test]
fn a_remux_pass_refuses_what_a_copy_cannot_do() {
    let with = |f: fn(&mut PassSpec)| {
        let mut s = remux(vec![by_id(0x1011), by_id(0x1100)]);
        f(&mut s);
        s
    };
    let track = |t: SideTrack| remux(vec![by_id(0x1011), t]);
    let transcode = |t: SideTrack| pass(SourceFormat::Mpegts, 0, Some(video(VideoEncoder::SvtAv1)), vec![t]);
    let opus = SideTrack::Opus {
        stream: 1,
        stream_id: Some(0x1100),
        channels: 2,
        bits_per_second: 160_000,
        resume: None,
        trim_samples: None,
        preroll_packets: 0,
        title: Title::Keep,
        default: DefaultFlag::Keep,
    };
    let cases: Vec<(PassSpec, &str, Option<u32>)> = vec![
        (with(|s| s.source.as_mut().unwrap().format = SourceFormat::Matroska), codes::REMUX, None),
        (with(|s| s.source.as_mut().unwrap().format = SourceFormat::Mov), codes::REMUX, None),
        (with(|s| s.video = Some(video(VideoEncoder::SvtAv1))), codes::REMUX, None),
        (with(|s| s.video = Some(VideoEncode { stream_id: Some(0x1011), ..video(VideoEncoder::X265) })), codes::REMUX, None),
        (with(|s| s.source.as_mut().unwrap().seek_cs = 350), codes::REMUX, None),
        (with(|s| s.attachments = true), codes::REMUX, None),
        (with(|s| s.covers = true), codes::REMUX, None),
        (with(|s| s.tracks.clear()), codes::BOUNDS, None),
        (track(copy(3, None)), codes::REMUX, Some(3)),
        (
            track(SideTrack::Copy {
                stream: 0,
                stream_id: Some(0x1100),
                drop_before: Some(600),
                subtitle: None,
                title: Title::Keep,
                default: DefaultFlag::Keep,
            }),
            codes::REMUX,
            Some(0x1100),
        ),
        (
            track(copy_with(0, |i, s, _, _| {
                *i = Some(0x1200);
                *s = Some(Subtitle { codec: SubtitleCodec::HdmvPgsSubtitle, action: SubtitleAction::Srt });
            })),
            codes::REMUX,
            Some(0x1200),
        ),
        (track(opus), codes::REMUX, Some(0x1100)),
        (track(by_id(0x1011)), codes::REMUX, Some(0x1011)),
        (track(lpcm(0x1011)), codes::REMUX, Some(0x1011)),
        (track(SideTrack::Unknown), codes::SPEC, None),
        (track(SideTrack::Lpcm { stream_id: 0x1100, title: Title::Set { text: String::new() }, default: DefaultFlag::Keep }), codes::TITLE, Some(0x1100)),
        (transcode(lpcm(0x1100)), codes::REMUX, Some(0x1100)),
        (transcode(truehd(0x1100)), codes::REMUX, Some(0x1100)),
        (pass(SourceFormat::Mpegts, 0, None, vec![truehd(0x1100)]), codes::REMUX, Some(0x1100)),
    ];
    for (i, (spec, code, stream)) in cases.iter().enumerate() {
        let r = linux(spec).unwrap_err();
        assert_eq!((r.code, r.stream), (*code, *stream), "case {i}: {spec:?}");
    }
    let newer: PassSpec =
        serde_json::from_str(r#"{"source":{"format":"mpegts"},"kind":"splice","tracks":[{"kind":"copy","stream":0,"stream_id":4113}]}"#).unwrap();
    assert_eq!(newer.kind, PassKind::Unknown);
    assert_eq!(linux(&newer).unwrap_err().code, codes::SPEC);
}

/// The kind and the remux tracks travel in JSON; a transcode leaves the
/// kind out, so its JSON is what it was. A remux pass names the field a
/// worker must read, so an older worker is never handed one.
#[test]
fn a_remux_pass_round_trips_and_names_its_field() {
    let spec = remux(vec![by_id(0x1011), lpcm(0x1100), truehd(0x1101)]);
    let json = serde_json::to_string(&spec).unwrap();
    assert!(json.contains(r#""kind":"remux""#), "{json}");
    assert!(json.contains(r#"{"kind":"lpcm","stream_id":4352}"#) && json.contains(r#"{"kind":"truehd","stream_id":4353}"#), "{json}");
    assert_eq!(serde_json::from_str::<PassSpec>(&json).unwrap(), spec);
    assert_eq!(spec.fields_used(), [fields::PROBE, fields::REMUX, fields::STREAM_ID]);
    assert_eq!(spec.fields_unread(&[fields::PROBE, fields::STREAM_ID]), [fields::REMUX]);
    for name in CASES {
        let json = serde_json::to_string(&case(name)).unwrap();
        assert!(!json.contains("remux") && !json.contains(r#""kind":"transcode""#), "{json}");
        assert!(!case(name).fields_used().contains(&fields::REMUX));
    }
    let older: PassSpec = serde_json::from_str(r#"{"source":{"format":"mpegts"},"tracks":[{"kind":"copy","stream":0}]}"#).unwrap();
    assert_eq!(older.kind, PassKind::Transcode);
}

/// The plan's colour description is set on the frames the encoder takes,
/// last in the video's filters, so the encoder and the muxer write it as
/// stated. No output option asks the graph to convert the pixels to it.
/// Only what the plan states is set. A build without `setparams` writes no
/// colour step: the frames keep the decoder's description.
#[test]
fn the_plans_colour_is_set_on_the_frames_without_converting_them() {
    let colour = Colour { primaries: Some(Primaries::Bt2020), transfer: Some(Transfer::Smpte2084), matrix: Some(Matrix::Bt2020Nc), range: Some(Range::Tv) };
    let vf = |c: &Command| c.argv.windows(2).find(|w| w[0] == "-vf").map(|w| w[1].clone());
    let stated = "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv";
    for encoder in VideoEncoder::ALL.iter().copied().filter(|e| e.is_software() && e.codec() != Some(Codec::H264)) {
        let spec = tuned(encoder, |v| {
            v.colour = Some(colour);
            v.bit_depth = BitDepth::Ten;
        });
        let c = linux(&spec).unwrap();
        assert_eq!(vf(&c), Some(format!("format=pix_fmts=yuv420p10le,{stated}")), "{encoder:?}");
        for flag in ["-color_primaries", "-color_trc", "-colorspace", "-color_range"] {
            assert!(!c.argv.iter().any(|a| a == flag), "{encoder:?} {flag}");
        }
        let without = listing(&["setparams"]);
        let bare = run_with(&spec, RELEASES[1], Os::Linux, Filters::Listed(&without)).unwrap();
        assert_eq!(vf(&bare), Some("format=pix_fmts=yuv420p10le".to_string()), "{encoder:?}");
    }
    let partly = tuned(VideoEncoder::X265, |v| v.colour = Some(Colour { transfer: Some(Transfer::AribStdB67), ..Colour::default() }));
    assert_eq!(vf(&linux(&partly).unwrap()), Some("format=pix_fmts=yuv420p|yuv420p10le,setparams=color_trc=arib-std-b67".to_string()));
    // On a hardware encoder the step comes after the upload.
    let vaapi = tuned(VideoEncoder::HevcVaapi, |v| {
        v.colour = Some(colour);
        v.bit_depth = BitDepth::Ten;
    });
    assert!(vf(&linux(&vaapi).unwrap()).unwrap().ends_with(&format!("hwupload,{stated}")));
}

/// A disc copy's LPCM, and Dolby Vision from a dual-layer source, need
/// Scryer's ffmpeg at the level that fixed each; below it the pass is
/// refused by the build's code, never run to a wrong output.
#[test]
fn lpcm_and_dual_layer_dolby_vision_need_their_fix_level() {
    let disc = remux(vec![by_id(0x1011), lpcm(0x1100)]);
    for fork in [None, Some(ForkLevel(3))] {
        assert_eq!(on_build(&disc, fork).map_err(|r| r.code), Err(codes::FFMPEG_BUILD), "{fork:?}");
    }
    let (decoders, encoders) = (["pcm_bluray".to_string()], ["flac".to_string()]);
    assert!(with_codecs(&disc, Codecs::Listed(&decoders), Codecs::Listed(&encoders)).is_ok());
    let dual = VideoEncode { rate: Some(RateControl::Crf { value: 30 }), dolby_vision: true, dolby_vision_dual_layer: true, ..video(VideoEncoder::SvtAv1) };
    let spec = pass(SourceFormat::Matroska, 0, Some(dual.clone()), vec![]);
    for fork in [None, Some(ForkLevel(3))] {
        assert_eq!(on_build(&spec, fork).map_err(|r| r.code), Err(codes::FFMPEG_BUILD), "{fork:?}");
    }
    let at_level = on_build(&spec, Some(ForkLevel::DOLBY_VISION_SINGLE_LAYER)).unwrap();
    // The flag changes no argument: the fixed build writes the RPU right.
    let single = pass(SourceFormat::Matroska, 0, Some(VideoEncode { dolby_vision_dual_layer: false, ..dual.clone() }), vec![]);
    assert_eq!(at_level.argv, on_build(&single, Some(ForkLevel(3))).unwrap().argv);
    assert!(spec.fields_used().contains(&fields::DOLBY_VISION_DUAL_LAYER));
    assert!(!single.fields_used().contains(&fields::DOLBY_VISION_DUAL_LAYER));
    // Only with Dolby Vision.
    let stray = pass(SourceFormat::Matroska, 0, Some(VideoEncode { dolby_vision: false, ..dual }), vec![]);
    assert_eq!(on_build(&stray, Some(ForkLevel(4))).map_err(|r| r.code), Err(codes::DOLBY_VISION));
}

#[test]
fn hardware_constant_quality_is_spelled_per_encoder() {
    use VideoEncoder::*;
    let settings = |encoder, value| {
        let v = VideoEncode { rate: Some(RateControl::Quality { value }), ..video(encoder) };
        let spec = pass(SourceFormat::Matroska, 0, Some(v), vec![]);
        assert_eq!(spec.fields_used(), vec![fields::RATE_QUALITY], "{encoder:?}");
        let c = linux(&spec).unwrap();
        let from = c.argv.iter().position(|a| a == "-c:v").unwrap() + 2;
        let to = c.argv.iter().position(|a| a == "-avoid_negative_ts").unwrap();
        c.argv[from..to].to_vec()
    };
    assert_eq!(settings(HevcQsv, 24), ["-global_quality", "24"]);
    assert_eq!(settings(Av1Qsv, 51), ["-global_quality", "51"]);
    assert_eq!(settings(HevcVaapi, 1), ["-global_quality", "1"]);
    assert_eq!(settings(HevcAmf, 22), ["-rc", "cqp", "-qp_i", "22", "-qp_p", "22"]);
    assert_eq!(settings(Av1Amf, 120), ["-rc", "cqp", "-qp_i", "120", "-qp_p", "120", "-qp_b", "120"]);
    assert_eq!(settings(HevcVulkan, 24), ["-rc_mode", "cqp", "-qp", "24"]);
    assert_eq!(settings(Av1Vulkan, 255), ["-rc_mode", "cqp", "-qp", "255"]);
    assert_eq!(settings(HevcVideotoolbox, 65), ["-q:v", "65"]);
}

/// The probe's constant-quality options are the ones a pass writes.
#[test]
fn constant_quality_args_are_what_a_pass_writes() {
    use VideoEncoder::*;
    for encoder in VideoEncoder::ALL {
        let Some(range) = encoder.quality_range() else { continue };
        let value = (range.start() + range.end()) / 2;
        let v = VideoEncode { rate: Some(RateControl::Quality { value }), ..video(encoder) };
        let c = linux(&pass(SourceFormat::Matroska, 0, Some(v), vec![])).unwrap();
        let from = c.argv.iter().position(|a| a == "-c:v").unwrap() + 2;
        let args = constant_quality_args(encoder, value).unwrap_or_else(|| panic!("{encoder:?}"));
        assert_eq!(c.argv[from..from + args.len()], args[..], "{encoder:?}");
    }
    for encoder in [HevcNvenc, Av1Nvenc] {
        assert_eq!(constant_quality_args(encoder, 30).unwrap(), ["-cq", "30"]);
    }
    for encoder in [X265, SvtAv1, Aom, Av1Vaapi] {
        assert_eq!(constant_quality_args(encoder, 24), None, "{encoder:?}");
    }
}

#[test]
fn hardware_constant_quality_is_refused_out_of_its_range_or_encoder() {
    use VideoEncoder::*;
    let refused = |encoder, value| {
        let v = VideoEncode { rate: Some(RateControl::Quality { value }), ..video(encoder) };
        pass(SourceFormat::Matroska, 0, Some(v), vec![]).validate().map_err(|r| r.code)
    };
    for (encoder, value) in [(HevcQsv, 0), (HevcQsv, 52), (HevcVaapi, 52), (HevcAmf, 52), (HevcVulkan, 52), (HevcVideotoolbox, 0), (HevcVideotoolbox, 101)] {
        assert_eq!(refused(encoder, value), Err(codes::ENCODER_PARAMS), "{encoder:?} {value}");
    }
    // No such mode: software encoders and NVENC have their own, and AV1
    // over VAAPI reads the value on two scales by the driver's mode.
    for encoder in [X265, SvtAv1, Aom, HevcNvenc, Av1Nvenc, Av1Vaapi] {
        assert_eq!(refused(encoder, 24), Err(codes::ENCODER_PARAMS), "{encoder:?}");
    }
    for (encoder, value) in [(HevcQsv, 1), (HevcAmf, 0), (Av1Amf, 255), (HevcVideotoolbox, 100)] {
        assert_eq!(refused(encoder, value), Ok(()), "{encoder:?} {value}");
    }
}

#[test]
fn nvenc_looks_ahead_with_spatial_aq() {
    for encoder in [VideoEncoder::HevcNvenc, VideoEncoder::Av1Nvenc] {
        let v = VideoEncode { rate: Some(RateControl::Cq { value: 24 }), ..video(encoder) };
        let c = linux(&pass(SourceFormat::Matroska, 0, Some(v), vec![])).unwrap();
        let at = c.argv.iter().position(|a| a == "-rc-lookahead").expect("lookahead");
        assert_eq!(&c.argv[at..at + 4], &scryer_transcode_command::NVENC_QUALITY[..], "{encoder:?}");
    }
}

fn words(v: &[&str]) -> Vec<String> {
    v.iter().map(|a| a.to_string()).collect()
}

/// The arguments after the video's map and the stream options every encode
/// sets, up to the side stream's first map.
fn video_options(c: &Command) -> Vec<String> {
    let start = c.argv.iter().position(|a| a == "demux").expect("the video's time base") + 1;
    let end = c.argv.iter().position(|a| a == SEGMENT_PATTERN).expect("the segment pattern") + 1;
    c.argv[start..end].to_vec()
}

/// `spec` with the bound an Expert pass needs: an hour of source.
fn ended(mut spec: PassSpec) -> PassSpec {
    spec.length_us = Some(3_600_000_000);
    spec
}

#[test]
fn expert_video_arguments_stand_in_for_the_typed_settings() {
    let v = VideoEncode {
        expert: Some(words(&["-c:v", "libx265", "-crf", "18", "-preset", "slow", "-x265-params", "aq-mode=3", "-pix_fmt", "yuv420p10le"])),
        cut_every_us: Some(150_000_337),
        ..video(VideoEncoder::X265)
    };
    let c = linux(&ended(pass(SourceFormat::Matroska, 0, Some(v.clone()), vec![copy(1, None)]))).unwrap();
    let expected = words(&[
        "-c:v",
        "libx265",
        "-crf",
        "18",
        "-preset",
        "slow",
        "-x265-params",
        "aq-mode=3",
        "-pix_fmt",
        "yuv420p10le",
        "-t",
        "3600.000000",
        "-force_key_frames",
        "expr:gte(t,n_forced*150.000337)",
        "-forced-idr",
        "1",
        "-avoid_negative_ts",
        "disabled",
        "-f",
        "segment",
        "-segment_time",
        "150.000337",
        "-segment_start_number",
        "0",
        "-segment_format",
        "matroska",
        "-segment_list",
        SEGMENT_LIST,
        "-segment_list_type",
        "csv",
        SEGMENT_PATTERN,
    ]);
    assert_eq!(video_options(&c), expected);
    // No format step of the pass's own: the operator's `-pix_fmt` chooses.
    assert!(!c.argv.iter().any(|a| a == "-vf"));
    let start = c.argv.iter().position(|a| a == "demux").unwrap() + 1;
    for (i, w) in c.written.iter().enumerate() {
        let operator = (start..start + 10).contains(&i);
        assert_eq!(*w == Written::Whole, operator, "argument {i}: {}", c.shown[i]);
    }
    // The bound is the pass's, after the operator's options: an Expert
    // pass without one is refused.
    assert_eq!(linux(&pass(SourceFormat::Matroska, 0, Some(v), vec![copy(1, None)])).unwrap_err().code, codes::BOUNDS);
}

#[test]
fn an_expert_filter_chain_runs_between_the_trim_and_the_upload() {
    let v = VideoEncode {
        expert: Some(words(&["-vf", "hqdn3d=2,unsharp", "-c:v", "hevc_vaapi", "-qp", "24"])),
        trim_us: Some(2_000_000),
        ..video(VideoEncoder::HevcVaapi)
    };
    let c = linux(&ended(pass(SourceFormat::Matroska, 100, Some(v), vec![]))).unwrap();
    let at = c.argv.iter().position(|a| a == "-vf").unwrap();
    let chain = &c.argv[at + 1];
    assert_eq!(chain, "trim=start=2.000000,hqdn3d=2,unsharp,format=pix_fmts=nv12|p010le,hwupload");
    let start = "trim=start=2.000000,".len();
    assert_eq!(c.written[at + 1], Written::Within(start..start + "hqdn3d=2,unsharp".len()));
    assert_eq!(c.written[at], Written::None);
    // The device the upload needs is the pass's.
    assert!(c.argv.windows(2).any(|w| w == ["-init_hw_device", "vaapi=tx"]));
    assert_eq!(c.argv[at + 2..at + 6], words(&["-c:v", "hevc_vaapi", "-qp", "24"]));
    // A chain that is all the operator's is all written.
    let v = VideoEncode { expert: Some(words(&["-vf", "hqdn3d=2", "-c:v", "libsvtav1"])), ..video(VideoEncoder::SvtAv1) };
    let c = linux(&ended(pass(SourceFormat::Matroska, 0, Some(v), vec![]))).unwrap();
    let at = c.argv.iter().position(|a| a == "-vf").unwrap();
    assert_eq!((c.argv[at + 1].as_str(), &c.written[at + 1]), ("hqdn3d=2", &Written::Whole));
}

/// A chain that names its own input or output link is joined to the
/// pass's filters through that label: a comma would leave the label and
/// the pass's filter each with a link no filter takes.
#[test]
fn an_expert_filter_chain_with_its_own_labels_is_joined_through_them() {
    let chain = |vf: &str| {
        let v = VideoEncode { expert: Some(words(&["-vf", vf, "-c:v", "hevc_vaapi"])), trim_us: Some(2_000_000), ..video(VideoEncoder::HevcVaapi) };
        let c = linux(&ended(pass(SourceFormat::Matroska, 100, Some(v), vec![]))).unwrap();
        let at = c.argv.iter().position(|a| a == "-vf").unwrap();
        (c.argv[at + 1].clone(), c.written[at + 1].clone())
    };
    let (value, written) = chain("[in]hqdn3d=2[out]");
    assert_eq!(value, "trim=start=2.000000[in];[in]hqdn3d=2[out];[out]format=pix_fmts=nv12|p010le,hwupload");
    let start = "trim=start=2.000000[in];".len();
    assert_eq!(written, Written::Within(start..start + "[in]hqdn3d=2[out]".len()));
    assert_eq!(chain(" [v] hqdn3d=2").0, "trim=start=2.000000[v]; [v] hqdn3d=2,format=pix_fmts=nv12|p010le,hwupload");
    assert_eq!(
        chain("split[a][b];[a][b]blend=all_mode=average [o] ").0,
        "trim=start=2.000000,split[a][b];[a][b]blend=all_mode=average [o] ;[o]format=pix_fmts=nv12|p010le,hwupload"
    );
    // Two labels at an end are not one link to join through: left as the
    // operator wrote them, as is a chain with none.
    assert_eq!(chain("[a][b]blend").0, "trim=start=2.000000,[a][b]blend,format=pix_fmts=nv12|p010le,hwupload");
    assert_eq!(chain("hqdn3d=2").0, "trim=start=2.000000,hqdn3d=2,format=pix_fmts=nv12|p010le,hwupload");

    let audio = |af: &str| {
        let mut spec = ended(pass(
            SourceFormat::Matroska,
            0,
            None,
            vec![SideTrack::Audio { stream: 1, stream_id: None, title: Default::default(), default: Default::default() }],
        ));
        spec.audio_arguments = words(&["-c:a", "libopus", "-af", af]);
        let c = linux(&spec).unwrap();
        let at = c.argv.iter().position(|a| a == "-af").unwrap();
        (c.argv[at + 1].clone(), c.written[at + 1].clone())
    };
    let (value, written) = audio("apad,volume=2[out]");
    assert_eq!(value, "apad,volume=2[out];[out]atrim=duration=3600.000000");
    assert_eq!(written, Written::Within(0.."apad,volume=2[out]".len()));
    assert_eq!(audio("asplit[a][b];[a][b]amix").0, "asplit[a][b];[a][b]amix,atrim=duration=3600.000000");
    assert_eq!(audio("[in]volume=2").0, "[in]volume=2,atrim=duration=3600.000000");
}

#[test]
fn expert_video_arguments_must_name_the_pass_encoder_and_leave_the_typed_settings_unset() {
    let refused = |v: VideoEncode| linux(&ended(pass(SourceFormat::Matroska, 0, Some(v), vec![]))).unwrap_err().code;
    let args = Some(words(&["-c:v", "libx265", "-crf", "20"]));
    assert_eq!(refused(VideoEncode { expert: args.clone(), ..video(VideoEncoder::SvtAv1) }), codes::EXPERT_ARGUMENTS);
    assert_eq!(refused(VideoEncode { expert: args.clone(), rate: Some(RateControl::Crf { value: 20 }), ..video(VideoEncoder::X265) }), codes::EXPERT_ARGUMENTS);
    assert_eq!(refused(VideoEncode { expert: args.clone(), bit_depth: BitDepth::Ten, ..video(VideoEncoder::X265) }), codes::EXPERT_ARGUMENTS);
    assert_eq!(
        refused(VideoEncode { expert: Some(words(&["-c:v", "hevc_nvenc"])), decode: hw(None), ..video(VideoEncoder::HevcNvenc) }),
        codes::EXPERT_ARGUMENTS
    );
    assert_eq!(refused(VideoEncode { expert: Some(words(&["-c:v", "libx265", "-i", "x"])), ..video(VideoEncoder::X265) }), codes::EXPERT_OPTION);
    // ffmpeg would read the word after `--` as one more output.
    assert_eq!(
        refused(VideoEncode { expert: Some(words(&["-c:v", "libx265", "--", "/any/writable/dir/x.mkv"])), ..video(VideoEncoder::X265) }),
        codes::EXPERT_OPTION
    );
    assert_eq!(refused(VideoEncode { expert: Some(words(&["-c:v", "libx265", "-c", "libx264"])), ..video(VideoEncoder::X265) }), codes::EXPERT_SPELLING);
    assert_eq!(
        refused(VideoEncode { expert: Some(words(&["-c:v", "libx265", "-segment_list_entry_prefix", "../../"])), ..video(VideoEncoder::X265) }),
        codes::EXPERT_OPTION
    );
}

#[test]
fn expert_audio_arguments_encode_the_audio_tracks_and_copies_stay_copies() {
    let audio = |stream| SideTrack::Audio { stream, stream_id: None, title: Default::default(), default: Default::default() };
    let mut spec = ended(pass(SourceFormat::Matroska, 0, None, vec![copy(0, None), audio(1), audio(2), copy(3, None)]));
    spec.audio_arguments = words(&["-c:a", "libopus", "-b:a", "128k", "-ac", "2"]);
    let c = linux(&spec).unwrap();
    let side = &c.argv[c.argv.iter().position(|a| a == "-map").unwrap()..];
    let expected = words(&[
        "-map",
        "0:0",
        "-map",
        "0:1",
        "-map",
        "0:2",
        "-map",
        "0:3",
        "-c:a",
        "libopus",
        "-b:a",
        "128k",
        "-ac",
        "2",
        "-af",
        "atrim=duration=3600.000000",
        "-c:0",
        "copy",
        "-c:3",
        "copy",
    ]);
    assert_eq!(side[..expected.len()], expected);
    let at = c.argv.iter().position(|a| a == "-c:a").unwrap();
    assert!(c.written[at..at + 6].iter().all(|w| *w == Written::Whole));
    assert!(c.written[..at].iter().chain(&c.written[at + 6..]).all(|w| *w == Written::None));
    // The bound comes after the operator's own chain, which is marked
    // within it.
    let mut padded = spec.clone();
    padded.audio_arguments = words(&["-c:a", "libopus", "-af", "apad,volume=2"]);
    let c = linux(&padded).unwrap();
    let af = c.argv.iter().position(|a| a == "-af").unwrap();
    assert_eq!(c.argv[af + 1], "apad,volume=2,atrim=duration=3600.000000");
    assert_eq!(c.written[af + 1], Written::Within(0.."apad,volume=2".len()));
    assert_eq!(c.argv[af - 2..af], words(&["-c:a", "libopus"]));

    let refused = |s: &PassSpec| linux(s).unwrap_err().code;
    let mut none = spec.clone();
    none.audio_arguments.clear();
    assert_eq!(refused(&none), codes::EXPERT_ARGUMENTS);
    let mut unused = ended(pass(SourceFormat::Matroska, 0, None, vec![copy(1, None)]));
    unused.audio_arguments = words(&["-c:a", "libopus"]);
    assert_eq!(refused(&unused), codes::EXPERT_ARGUMENTS);
    let mut endless = spec.clone();
    endless.length_us = None;
    assert_eq!(refused(&endless), codes::BOUNDS);
    let mut seek = spec.clone();
    seek.source.as_mut().unwrap().seek_cs = 500;
    assert_eq!(refused(&seek), codes::BOUNDS);
    let mut output = spec.clone();
    output.audio_arguments.push("side.mka".into());
    assert_eq!(refused(&output), codes::EXPERT_WORD);
    let mut subtitles = spec.clone();
    subtitles.audio_arguments.push("-sn".into());
    assert_eq!(refused(&subtitles), codes::EXPERT_OPTION);
    assert_eq!(spec.fields_used(), vec![fields::EXPERT_AUDIO, fields::EXPERT_LENGTH]);
}

/// A comparison of `encoder` over 30 s of an HEVC source from 61.5 s.
fn comparison(encoder: VideoEncoder) -> PassSpec {
    let mut spec = pass(SourceFormat::Matroska, 6150, Some(video(encoder)), vec![]);
    spec.kind = PassKind::Compare;
    spec.length_us = Some(30_000_000);
    spec.compare = Some(compare::Compare { source_codec: compare::CompareCodec::Hevc });
    spec
}

const COPIED: &str = "/scratch/compare/source.mp4";

fn compare_on(spec: &PassSpec, release: FfmpegRelease, os: Os) -> Result<CompareCommands, Refusal> {
    compare_with(spec, release, os, None)
}

fn compare_with(spec: &PassSpec, release: FfmpegRelease, os: Os, bitstream_filters: Option<&[String]>) -> Result<CompareCommands, Refusal> {
    let (d, all) = (devices(), listing(&[]));
    translate_compare(
        spec,
        &Dialect::for_build(Some(release), os).unwrap(),
        &PassContext {
            input: Input::Link(URL),
            devices: &d,
            filters: Filters::Listed(&all),
            decoders: Default::default(),
            encoders: Default::default(),
            fork: None,
        },
        COPIED,
        bitstream_filters,
    )
}

/// The copy takes the source's video from the key frame at or before the
/// seek, as it is, into an MP4 file browsers play; the encode reads that
/// copy from its start into another MP4 file, never into segments, on
/// every release and OS.
#[test]
fn a_comparison_copies_the_stretch_then_encodes_the_copy() {
    let spec = comparison(VideoEncoder::X265);
    assert_eq!(spec.fields_used(), vec![fields::COMPARE]);
    let copy = words(&[
        "-nostdin",
        "-n",
        "-loglevel",
        "level+info",
        "-progress",
        "pipe:2",
        "-ss",
        "61.50",
        "-f",
        "matroska",
        "-protocol_whitelist",
        "http,tcp",
        "-i",
        URL,
        "-map",
        "0:V:0",
        "-an",
        "-sn",
        "-dn",
        "-c:v",
        "copy",
        "-bsf:v",
        "hevc_mp4toannexb",
        "-tag:v",
        "hvc1",
        "-t",
        "30.000000",
        "-movflags",
        "+faststart",
        "-f",
        "mp4",
        compare::COMPARE_SOURCE_FILE,
    ]);
    for release in RELEASES {
        for os in OSES {
            let c = compare_on(&spec, release, os).unwrap_or_else(|e| panic!("{release} {os:?}: {e:?}"));
            assert_eq!(c.copy.argv, copy, "{release} {os:?}");
            assert!(!c.copy.shown.iter().any(|a| a.contains("127.0.0.1")));
            let e = &c.encode.argv;
            let input = e.iter().position(|a| a == "-i").expect("an input");
            assert_eq!(e[input - 3..=input + 1], words(&["mov", "-protocol_whitelist", "file", "-i", &format!("file:{COPIED}")])[..], "{release} {os:?}");
            assert!(!e.iter().any(|a| a == "-ss" || a == "segment" || a == "-segment_list"), "{e:?}");
            assert_eq!(e[e.len() - 7..], words(&["-tag:v", "hvc1", "-movflags", "+faststart", "-f", "mp4", compare::COMPARE_ENCODE_FILE])[..]);
            assert!(!c.encode.stdout && c.encode.segment_list.is_none() && !c.encode.attachments);
        }
    }
    // An AV1 encode keeps the MP4 muxer's own tag.
    let av1 = compare_on(&comparison(VideoEncoder::SvtAv1), RELEASES[1], Os::Linux).unwrap();
    assert!(!av1.encode.argv.iter().any(|a| a == "-tag:v"));
    assert!(av1.encode.argv.iter().any(|a| a == "libsvtav1"));
    // An H.264 source keeps the MP4 muxer's own tag on the copy.
    let mut h264 = comparison(VideoEncoder::X265);
    h264.compare = Some(compare::Compare { source_codec: compare::CompareCodec::H264 });
    let h264_copy = compare_on(&h264, RELEASES[1], Os::Linux).unwrap().copy.argv;
    assert!(!h264_copy.iter().any(|a| a == "-tag:v"));
    // Each copy goes through its codec's Annex B filter, so parameter sets
    // carried only in the packets reach the MP4 header.
    let filter_of = |argv: &[String]| argv.iter().position(|a| a == "-bsf:v").map(|i| argv[i + 1].clone());
    assert_eq!(filter_of(&h264_copy).as_deref(), Some("h264_mp4toannexb"));
    // An ffmpeg known not to have the filter is not asked for it.
    let listed = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    let without = compare_with(&spec, RELEASES[1], Os::Linux, Some(&listed(&["noise"]))).unwrap();
    assert_eq!(filter_of(&without.copy.argv), None);
    let with = compare_with(&spec, RELEASES[1], Os::Linux, Some(&listed(&["noise", "hevc_mp4toannexb"]))).unwrap();
    assert_eq!(filter_of(&with.copy.argv).as_deref(), Some("hevc_mp4toannexb"));
    // AV1 and VP9 copies take none.
    let mut av1_source = comparison(VideoEncoder::X265);
    av1_source.compare = Some(compare::Compare { source_codec: compare::CompareCodec::Av1 });
    assert_eq!(filter_of(&compare_on(&av1_source, RELEASES[1], Os::Linux).unwrap().copy.argv), None);
}

/// Expert arguments encode the copy as they would the source, into the
/// comparison's file.
#[test]
fn a_comparison_runs_expert_arguments_into_its_file() {
    let mut spec = comparison(VideoEncoder::X265);
    spec.video.as_mut().unwrap().expert = Some(words(&["-c:v", "libx265", "-crf", "18", "-preset", "slow"]));
    let c = compare_on(&spec, RELEASES[1], Os::Linux).unwrap();
    let e = &c.encode.argv;
    assert!(e.windows(2).any(|w| w == ["-crf", "18"]), "{e:?}");
    assert_eq!(e.last().map(String::as_str), Some(compare::COMPARE_ENCODE_FILE));
}

/// What a comparison refuses, and that the job translator refuses it.
#[test]
fn a_comparison_carries_one_bounded_video_and_nothing_else() {
    let refused = |s: &PassSpec| compare_on(s, RELEASES[1], Os::Linux).map(|_| ()).unwrap_err().code;
    let ok = comparison(VideoEncoder::X265);
    assert_eq!(linux(&ok).unwrap_err().code, codes::SPEC);
    let mut s = ok.clone();
    s.video = None;
    assert_eq!(refused(&s), codes::SPEC);
    let mut s = ok.clone();
    s.compare = None;
    assert_eq!(refused(&s), codes::SPEC);
    let mut s = ok.clone();
    s.compare = Some(compare::Compare { source_codec: compare::CompareCodec::Unknown });
    assert_eq!(refused(&s), codes::SPEC);
    let mut s = ok.clone();
    s.tracks = vec![copy(1, None)];
    assert_eq!(refused(&s), codes::SPEC);
    let mut s = ok.clone();
    s.attachments = true;
    assert_eq!(refused(&s), codes::SPEC);
    for l in [None, Some(0), Some(compare::MAX_COMPARE_US + 1)] {
        let mut s = ok.clone();
        s.length_us = l;
        assert_eq!(refused(&s), codes::BOUNDS, "{l:?}");
    }
    let mut s = ok.clone();
    s.video.as_mut().unwrap().cuts_us = vec![10_000_000];
    assert_eq!(refused(&s), codes::SPEC);
    // Comparison facts on a job's pass.
    let mut s = pass(SourceFormat::Matroska, 0, Some(video(VideoEncoder::X265)), vec![]);
    s.compare = ok.compare;
    assert_eq!(linux(&s).unwrap_err().code, codes::SPEC);
    // A comparison travels, and a build without the kind decodes it as
    // one it does not know.
    let json = serde_json::to_value(&ok).unwrap();
    assert_eq!(json["kind"], "compare");
    assert_eq!(json["compare"]["source_codec"], "hevc");
    assert_eq!(serde_json::from_value::<PassSpec>(json).unwrap(), ok);
}

/// Every H.264 encoder is asked for the High profile, with the same rate
/// controls as its family's HEVC encoder; libx264 takes x264's own presets
/// and tunes, a capped rate over a buffer, and forced key frames as IDRs.
#[test]
fn h264_encoders_write_the_high_profile_and_their_familys_rate_control() {
    use VideoEncoder::*;
    let line = |e: VideoEncoder, f: &dyn Fn(&mut VideoEncode)| {
        let mut v = video(e);
        f(&mut v);
        let os = match e.family() {
            Some(HwFamily::Videotoolbox) => Os::Macos,
            Some(HwFamily::Amf) => Os::Windows,
            _ => Os::Linux,
        };
        run(&pass(SourceFormat::Matroska, 0, Some(v), vec![]), RELEASES[1], os).map(|c| c.argv.join(" ")).map_err(|r| r.code)
    };
    let x264 = line(X264, &|v| {
        v.preset = Some(Preset::X264 { speed: X265Speed::Slow });
        v.tune = Some(Tune::X264 { tune: X264Tune::Film });
        v.rate = Some(RateControl::Crf { value: 20 });
        v.cap = Some(RateCap { max_kbps: 8_000, buffer_kbits: Some(16_000) });
        v.key_frames_us = vec![2_000_000];
    })
    .unwrap();
    assert!(x264.contains("-vf format=pix_fmts=yuv420p -c:v libx264 -preset slow -crf 20 -maxrate 8000k -bufsize 16000k -tune film -profile:v high"), "{x264}");
    assert!(x264.contains("-force_key_frames 2.000000 -forced-idr 1"), "{x264}");
    let quality = [
        (H264Nvenc, RateControl::Cq { value: 23 }, "-c:v h264_nvenc -cq 23 -profile:v high -rc-lookahead 32 -spatial-aq 1"),
        (H264Qsv, RateControl::Quality { value: 23 }, "-c:v h264_qsv -global_quality 23 -profile:v high"),
        (H264Vaapi, RateControl::Quality { value: 23 }, "-c:v h264_vaapi -global_quality 23 -profile:v high"),
        (H264Amf, RateControl::Quality { value: 23 }, "-c:v h264_amf -rc cqp -qp_i 23 -qp_p 23 -qp_b 23 -profile:v high"),
        (H264Vulkan, RateControl::Quality { value: 23 }, "-c:v h264_vulkan -rc_mode cqp -qp 23 -profile:v high"),
        (H264Videotoolbox, RateControl::Quality { value: 60 }, "-c:v h264_videotoolbox -q:v 60 -profile:v high"),
    ];
    for (e, rate, want) in quality {
        let got = line(e, &|v| v.rate = Some(rate)).unwrap();
        assert!(got.contains(want), "{e:?}: {got}");
    }
    assert_eq!(line(X264, &|v| v.rate = Some(RateControl::Crf { value: 52 })), Err(codes::ENCODER_PARAMS));
    assert_eq!(line(H264Nvenc, &|v| v.rate = Some(RateControl::Cq { value: 52 })), Err(codes::ENCODER_PARAMS));
    assert_eq!(line(X264, &|v| v.cap = Some(RateCap { max_kbps: 8_000, buffer_kbits: None })), Err(codes::ENCODER_PARAMS));
    assert_eq!(line(X264, &|v| v.preset = Some(Preset::X265 { speed: X265Speed::Slow })), Err(codes::ENCODER_PARAMS));
    assert_eq!(line(X265, &|v| v.tune = Some(Tune::X264 { tune: X264Tune::Film })), Err(codes::ENCODER_PARAMS));
    for e in VideoEncoder::ALL.into_iter().filter(|e| e.codec() == Some(Codec::H264)) {
        let named = serde_json::to_string(&e).unwrap();
        let name = Dialect::for_build(Some(RELEASES[1]), Os::Linux).unwrap().encoder_name(e).unwrap();
        assert_eq!(named.trim_matches('"'), if e == X264 { "x264" } else { name }, "{e:?}");
        let fields = pass(SourceFormat::Matroska, 0, Some(video(e)), vec![]).fields_used();
        assert_eq!(fields, ["h264"], "{e:?}");
    }
}

/// H.264 is SDR at 8 bits: ten bits, HDR metadata, Dolby Vision or a picture
/// stated as PQ, HLG or BT.2020 are refused unless a tone map makes it SDR.
/// An unstated colour is taken as the core's to know.
#[test]
fn h264_is_refused_more_than_8_bit_sdr() {
    use VideoEncoder::*;
    let check = |e: VideoEncoder, f: &dyn Fn(&mut VideoEncode)| linux(&tuned(e, |v| f(v))).map(|_| ()).map_err(|r| r.code);
    let pq = Colour { primaries: Some(Primaries::Bt2020), transfer: Some(Transfer::Smpte2084), matrix: Some(Matrix::Bt2020Nc), range: Some(Range::Tv) };
    for e in [X264, H264Vaapi, H264Nvenc] {
        assert_eq!(check(e, &|_| {}), Ok(()), "{e:?}");
        assert_eq!(check(e, &|v| v.bit_depth = BitDepth::Eight), Ok(()), "{e:?}: 8 bits needs no statement on H.264");
        assert_eq!(check(e, &|v| v.bit_depth = BitDepth::Ten), Err(codes::SDR_ONLY), "{e:?}");
        assert_eq!(check(e, &|v| v.colour = Some(pq)), Err(codes::SDR_ONLY), "{e:?}");
        for t in [Transfer::Smpte2084, Transfer::AribStdB67] {
            assert_eq!(check(e, &|v| v.colour = Some(Colour { transfer: Some(t), ..Colour::default() })), Err(codes::SDR_ONLY), "{e:?} {t:?}");
        }
        assert_eq!(check(e, &|v| v.colour = Some(Colour { primaries: Some(Primaries::Bt2020), ..Colour::default() })), Err(codes::SDR_ONLY), "{e:?}");
        assert_eq!(check(e, &|v| v.hdr = Some(Hdr::default())), Err(codes::SDR_ONLY), "{e:?}");
        assert_eq!(check(e, &|v| v.dolby_vision = true), Err(codes::SDR_ONLY), "{e:?}");
        let mapped = |v: &mut VideoEncode| v.tonemap = Some(Tonemap { source: TonemapSource::Pq, peak_nits: None });
        assert_eq!(check(e, &mapped), Ok(()), "{e:?}: tone mapped");
        assert_eq!(
            check(e, &|v| {
                mapped(v);
                v.bit_depth = BitDepth::Ten;
            }),
            Err(codes::SDR_ONLY),
            "{e:?}"
        );
    }
}

fn pq(peak_nits: Option<u16>) -> Option<Tonemap> {
    Some(Tonemap { source: TonemapSource::Pq, peak_nits })
}

/// The tone map: after the scale, linear at 100 cd/m², BT.709 primaries,
/// Möbius at the stated peak with no desaturation, BT.709 limited range,
/// then the encoder's depth, tagged BT.709 throughout.
#[test]
fn a_tone_map_follows_the_scale_and_tags_the_picture_bt709() {
    let spec = tuned(VideoEncoder::X265, |v| {
        v.scale = Some(Scale { width: 1920, height: 1080 });
        v.tonemap = pq(Some(4000));
        v.rate = Some(RateControl::Crf { value: 20 });
    });
    let c = linux(&spec).unwrap();
    let vf = c.argv.windows(2).find(|w| w[0] == "-vf").map(|w| w[1].clone()).unwrap();
    assert_eq!(
        vf,
        "scale=w=1920:h=1080:flags=lanczos,\
         zscale=transferin=smpte2084:primariesin=bt2020:matrixin=bt2020nc:transfer=linear:npl=100,\
         format=pix_fmts=gbrpf32le,\
         zscale=primaries=bt709,\
         tonemap=tonemap=mobius:desat=0:peak=40.00,\
         zscale=transfer=bt709:matrix=bt709:range=tv,\
         sidedata=mode=delete:type=MASTERING_DISPLAY_METADATA,\
         sidedata=mode=delete:type=CONTENT_LIGHT_LEVEL,\
         format=pix_fmts=yuv420p,\
         setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv"
    );
    // HLG, the default peak, ten bits asked for.
    let hlg = tuned(VideoEncoder::SvtAv1, |v| {
        v.tonemap = Some(Tonemap { source: TonemapSource::Hlg, peak_nits: None });
        v.bit_depth = BitDepth::Ten;
    });
    let vf = linux(&hlg).unwrap().argv.windows(2).find(|w| w[0] == "-vf").map(|w| w[1].clone()).unwrap();
    assert!(vf.starts_with("zscale=transferin=arib-std-b67:"), "{vf}");
    assert!(vf.contains("tonemap=tonemap=mobius:desat=0:peak=10.00,") && vf.contains(",format=pix_fmts=yuv420p10le,"), "{vf}");
    // Wire form: left out when unset, and a later source decodes and is
    // refused.
    assert!(!serde_json::to_string(&video(VideoEncoder::X265)).unwrap().contains("tonemap"));
    let json = serde_json::to_string(&VideoEncode { tonemap: pq(Some(1000)), ..video(VideoEncoder::X264) }).unwrap();
    assert!(json.contains(r#""tonemap":{"source":"pq","peak_nits":1000}"#), "{json}");
    let newer: PassSpec =
        serde_json::from_str(r#"{"source":{"format":"matroska"},"video":{"encoder":"x264","tonemap":{"source":"dolby_vision_profile_9"}}}"#).unwrap();
    assert_eq!(linux(&newer).unwrap_err().code, codes::TONEMAP);
    assert_eq!(tuned(VideoEncoder::X265, |v| v.tonemap = pq(None)).fields_used(), ["tonemap"]);
}

/// A hardware encoder is given tone-mapped frames from memory: a hardware
/// decoder hands its frames over, and VAAPI and Vulkan encoders get them
/// uploaded again.
#[test]
fn a_tone_map_runs_in_memory_around_a_hardware_encoder() {
    let vf = |c: &Command| c.argv.windows(2).find(|w| w[0] == "-vf").map(|w| w[1].clone()).unwrap();
    let mapped = |e: VideoEncoder, decode: Decode| VideoEncode { tonemap: pq(Some(1000)), decode, ..video(e) };
    let nvenc = linux(&pass(SourceFormat::Matroska, 0, Some(mapped(VideoEncoder::H264Nvenc, hw(None))), vec![])).unwrap();
    let line = nvenc.argv.join(" ");
    assert!(line.contains("-hwaccel cuda") && !line.contains("-hwaccel_output_format"), "{line}");
    assert!(vf(&nvenc).ends_with(
        ",sidedata=mode=delete:type=CONTENT_LIGHT_LEVEL,format=pix_fmts=nv12,setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv"
    ));
    let vaapi = linux(&pass(SourceFormat::Matroska, 0, Some(mapped(VideoEncoder::HevcVaapi, hw(Some("gpu0")))), vec![])).unwrap();
    let line = vaapi.argv.join(" ");
    assert!(line.contains(&format!("-init_hw_device vaapi=tx:{DEVICE} -filter_hw_device tx -hwaccel vaapi -hwaccel_device tx")), "{line}");
    assert!(!line.contains("-hwaccel_output_format"), "{line}");
    assert!(vf(&vaapi).contains(",format=pix_fmts=nv12,hwupload,setparams="), "{}", vf(&vaapi));
    let ten = VideoEncode { bit_depth: BitDepth::Ten, ..mapped(VideoEncoder::HevcVaapi, Decode::Software) };
    let c = linux(&pass(SourceFormat::Matroska, 0, Some(ten), vec![])).unwrap();
    assert!(vf(&c).contains(",format=pix_fmts=p010le,hwupload,"), "{}", vf(&c));
    // 8 bits from a hardware HEVC encoder is the tone map's to ask for.
    let eight = VideoEncode { bit_depth: BitDepth::Eight, ..mapped(VideoEncoder::HevcNvenc, Decode::Software) };
    assert!(linux(&pass(SourceFormat::Matroska, 0, Some(eight), vec![])).is_ok());
}

/// What a tone map refuses, by code.
#[test]
fn a_tone_map_is_refused_by_code() {
    let check = |f: &dyn Fn(&mut VideoEncode)| {
        linux(&tuned(VideoEncoder::X265, |v| {
            v.tonemap = pq(None);
            f(v)
        }))
        .map(|_| ())
        .map_err(|r| r.code)
    };
    assert_eq!(check(&|_| {}), Ok(()));
    assert_eq!(check(&|v| v.tonemap = Some(Tonemap { source: TonemapSource::DolbyVisionProfile5, peak_nits: None })), Err(codes::TONEMAP));
    assert_eq!(check(&|v| v.hdr = Some(Hdr::default())), Err(codes::TONEMAP));
    assert_eq!(check(&|v| v.colour = Some(Colour { primaries: Some(Primaries::Bt2020), ..Colour::default() })), Err(codes::TONEMAP));
    assert_eq!(check(&|v| v.colour = Some(Colour { range: Some(Range::Pc), ..Colour::default() })), Err(codes::TONEMAP));
    assert_eq!(check(&|v| v.colour = Some(Colour { transfer: Some(Transfer::Bt709), ..Colour::default() })), Ok(()));
    assert_eq!(
        check(&|v| {
            v.dolby_vision = true;
            v.bit_depth = BitDepth::Ten;
            v.cap = Some(RateCap { max_kbps: 8_000, buffer_kbits: Some(16_000) });
        }),
        Err(codes::TONEMAP)
    );
    for peak in [99, 10_001] {
        assert_eq!(check(&|v| v.tonemap = pq(Some(peak))), Err(codes::BOUNDS), "{peak}");
    }
    for peak in [100, 10_000] {
        assert_eq!(check(&|v| v.tonemap = pq(Some(peak))), Ok(()), "{peak}");
    }
    // Expert arguments write their own filters.
    let expert = VideoEncode { tonemap: pq(None), expert: Some(vec!["-c:v".into(), "libx265".into()]), ..video(VideoEncoder::X265) };
    let mut spec = pass(SourceFormat::Matroska, 0, Some(expert), vec![]);
    spec.length_us = Some(10_000_000);
    assert_eq!(linux(&spec).unwrap_err().code, codes::EXPERT_ARGUMENTS);
    // A build without the filters.
    let spec = tuned(VideoEncoder::X265, |v| v.tonemap = pq(None));
    for missing in ["zscale", "tonemap", "sidedata"] {
        let without = listing(&[missing]);
        let r = run_with(&spec, RELEASES[1], Os::Linux, Filters::Listed(&without)).unwrap_err();
        assert_eq!((r.code, r.filter.as_deref()), (codes::FILTER, Some(missing)));
    }
}

/// A DVD title's remux first lists the streams its source holds, with the
/// pass's own probe limits, demuxer and video codec; the copy then leaves
/// out the declared streams ffmpeg did not find, by id.
#[test]
fn a_program_stream_remux_lists_its_streams_first_and_keeps_what_it_found() {
    let mut spec = remux(vec![by_id(0x1e0), by_id(0x81), by_id(0x80), by_id(0x20), by_id(0x21)]);
    let source = spec.source.as_mut().unwrap();
    source.format = SourceFormat::Mpeg;
    source.video_codec = Some(InputVideoCodec::Mpeg2video);
    assert!(needs_presence(&spec));
    let d = devices();
    let decoders = ["mpeg2video".to_string()];
    let ctx = PassContext {
        input: Input::Link(URL),
        devices: &d,
        filters: Filters::Unknown,
        decoders: Codecs::Listed(&decoders),
        encoders: Codecs::Unknown,
        fork: None,
    };
    let c = translate_presence(&spec, &ctx).unwrap();
    let want: Vec<String> = [
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "info",
        "-analyzeduration",
        "600000000",
        "-probesize",
        &MAX_PROBE_BYTES.to_string(),
        "-f",
        "mpeg",
        "-c:v",
        "mpeg2video",
        "-protocol_whitelist",
        "http,tcp",
        "-i",
        URL,
    ]
    .map(String::from)
    .to_vec();
    assert_eq!(c.argv, want);
    assert!(!c.stdout);
    // Its video decoder is held to the listing as the copy's is.
    let none: [String; 0] = [];
    let unlisted = PassContext { decoders: Codecs::Listed(&none), ..ctx };
    assert_eq!(translate_presence(&spec, &unlisted).unwrap_err().code, codes::VIDEO_DECODER);

    // What ffmpeg logs of the input: the second subpicture stream has no
    // packet, and an output's streams are not the input's.
    let log = b"Input #0, mpeg, from 'file:x':\n  Duration: 00:22:11.16, start: 0.066633, bitrate: 1 kb/s\n  Stream #0:0[0x1e0]: Video: mpeg2video (Main), yuv420p(tv, top first), 720x480 [SAR 8:9 DAR 4:3], 29.97 fps\n  Stream #0:1[0x80]: Audio: ac3, 48000 Hz, stereo, fltp, 192 kb/s\n  Stream #0:2[0x81]: Audio: ac3, 48000 Hz, 5.1(side), fltp, 448 kb/s\n  Stream #0:3[0x20]: Subtitle: dvd_subtitle\n  Stream #0:4: Data: none\nStream #1:0[0x21]: Subtitle: dvd_subtitle\n  Stream #0:5[0xzz]: Audio: ac3\nAt least one output file must be specified\n";
    let present = present_streams(log);
    assert_eq!(present, [0x1e0, 0x80, 0x81, 0x20]);
    let (kept, carried) = keep_present(&spec, &present);
    // In the spec's order, not ffmpeg's; the absent one is gone.
    assert_eq!(carried, [0x1e0, 0x81, 0x80, 0x20]);
    assert_eq!(kept.tracks.len(), 4);
    kept.validate().unwrap();
    // Not for MPEG-TS, nor for a transcode.
    let ts = remux(vec![by_id(0x1011)]);
    assert!(!needs_presence(&ts));
    assert_eq!(translate_presence(&ts, &ctx).unwrap_err().code, codes::SPEC);
}

/// The `-vf` a pass writes, up to the pixel format the encoder is given.
fn video_filter(spec: &PassSpec) -> String {
    let c = linux(spec).unwrap();
    let vf = c.argv.iter().position(|a| a == "-vf").expect("a video filter");
    let (fields, format) = c.argv[vf + 1].split_once(",format=").expect("the pixel format last");
    assert!(!format.contains(','), "{format}");
    fields.to_string()
}

/// A field treatment comes first in the video's filters: a deinterlace
/// before the trim, an inverse telecine from the cycle before its trim with
/// its frames counted on from that cycle; and the pass names the field a
/// worker must read.
#[test]
fn a_field_treatment_leads_the_video_filters() {
    let with = |fields: Fields, trim_us: Option<u64>, seek_cs: u32| {
        pass(SourceFormat::Matroska, seek_cs, Some(VideoEncode { fields: Some(fields), trim_us, ..video(VideoEncoder::X265) }), vec![])
    };
    let bwdif = "bwdif=mode=send_field:parity=auto:deint=all";
    assert_eq!(video_filter(&with(Fields::Deinterlace, None, 0)), bwdif);
    assert_eq!(video_filter(&with(Fields::Deinterlace, Some(61_500_000), 5_950)), format!("{bwdif},trim=start=61.500000"));
    let ivtc = "fieldmatch=order=auto:combmatch=full,yadif=mode=send_frame:parity=auto:deint=interlaced,decimate,settb=expr=1/240000";
    let first = Fields::InverseTelecine { first_frame_us: 1_500_000 };
    assert_eq!(video_filter(&with(first, None, 0)), format!("{ivtc},setpts=expr=360000+(N+0)*10010"));
    // On the first frame of the ninth cycle: read from the eighth cycle's
    // first frame (35 frames in), half a frame early, and count on from its
    // 28th film frame. The seek, a second from the source's start, is
    // before that.
    assert_eq!(video_filter(&with(first, Some(2_834_667), 100)), format!("trim=start=2.651150,{ivtc},setpts=expr=360000+(N+28)*10010,trim=start=2.834667"));
    let spec = with(Fields::Deinterlace, None, 0);
    assert!(spec.fields_used().contains(&fields::FIELDS), "{:?}", spec.fields_used());
    // Film's rate: every frame to its film frame's time, the trim on those
    // times, then the rate stated, counted from the first frame kept.
    let film = Fields::FilmRate { first_frame_us: 1_500_000 };
    let snap = "settb=expr=1/240000,setpts=expr=360000+round((PTS-360000)/10010)*10010";
    let rate = "setpts=expr=if(N\\,PREV_OUTPTS+10010\\,PTS-360000),fps=fps=24000/1001,settb=expr=1/240000,setpts=expr=PTS+360000";
    assert_eq!(video_filter(&with(film, None, 0)), format!("{snap},{rate}"));
    assert_eq!(video_filter(&with(film, Some(61_500_000), 5_900)), format!("{snap},trim=start=61.500000,{rate}"));
    // Its field, and a measure's that asks for it, are a newer worker's to
    // read; a measure that does not ask needs only the older one.
    let named = |f: Fields| with(f, None, 0).fields_used();
    assert_eq!(named(film), [fields::FIELDS, fields::FILM_RATE]);
    assert_eq!(named(Fields::Measure { duration_us: 9, film_rate: true }), [fields::FIELDS, fields::FILM_RATE]);
    assert_eq!(named(Fields::Measure { duration_us: 9, film_rate: false }), [fields::FIELDS]);
}

/// The read of every frame's time: the whole source, unseeked, each frame
/// printed under a key of its own with nothing judged.
#[test]
fn the_read_of_every_frames_time_decodes_the_whole_source() {
    let video = VideoEncode { fields: Some(Fields::Measure { duration_us: 60_000_000, film_rate: true }), ..video(VideoEncoder::X265) };
    let spec = pass(SourceFormat::Matroska, 0, Some(video), vec![]);
    let d = devices();
    let ctx =
        PassContext { input: Input::Link(URL), devices: &d, filters: Filters::Unknown, decoders: Default::default(), encoders: Default::default(), fork: None };
    let c = translate_field_scan(&spec, &ctx, None, FieldRead::EveryTime).unwrap();
    assert!(!c.argv.iter().any(|a| a == "-ss" || a == "-frames:v"), "{:?}", c.argv);
    let vf = c.argv.windows(2).find(|w| w[0] == "-vf").map(|w| w[1].as_str());
    assert_eq!(vf, Some("metadata=mode=add:key=scryer.frame:value=1,metadata=mode=print:file=pipe\\\\:1:key=scryer.frame"));
}

/// A comparison's encode treats the copy's fields as the job's encode
/// treats the source's: an inverse telecine counts its film frames from the
/// copy's first frame, which is at zero; a measure is resolved first.
#[test]
fn a_comparison_treats_the_copys_fields() {
    let with = |fields: Fields| {
        let mut spec = comparison(VideoEncoder::X265);
        spec.video.as_mut().unwrap().fields = Some(fields);
        spec
    };
    let vf = |c: &CompareCommands| {
        let at = c.encode.argv.iter().position(|a| a == "-vf").expect("a video filter");
        c.encode.argv[at + 1].clone()
    };
    let ivtc = compare_on(&with(Fields::InverseTelecine { first_frame_us: 1_500_000 }), RELEASES[1], Os::Linux).unwrap();
    assert!(
        vf(&ivtc).starts_with(
            "fieldmatch=order=auto:combmatch=full,yadif=mode=send_frame:parity=auto:deint=interlaced,decimate,settb=expr=1/240000,setpts=expr=0+(N+0)*10010,"
        ),
        "{}",
        vf(&ivtc)
    );
    // The copy is the source as it is.
    assert!(!ivtc.copy.argv.iter().any(|a| a == "-vf"));
    let deinterlaced = compare_on(&with(Fields::Deinterlace), RELEASES[1], Os::Linux).unwrap();
    assert!(vf(&deinterlaced).starts_with("bwdif=mode=send_field:parity=auto:deint=all,"), "{}", vf(&deinterlaced));
    // Film's rate changes no picture: the copy's own times stay.
    let film = compare_on(&with(Fields::FilmRate { first_frame_us: 1_500_000 }), RELEASES[1], Os::Linux).unwrap();
    assert!(!film.encode.argv.iter().any(|a| a.contains("setpts") || a.contains("fps=")), "{:?}", film.encode.argv);
    let measure = with(Fields::Measure { duration_us: 600_000_000, film_rate: false });
    measure.validate().unwrap();
    assert_eq!(compare_on(&measure, RELEASES[1], Os::Linux).unwrap_err().code, codes::SPEC);
}

/// What a field treatment cannot do is refused before any ffmpeg runs.
#[test]
fn a_field_treatment_refuses_what_it_cannot_do() {
    let with = |fields: Fields, trim_us: Option<u64>, seek_cs: u32| {
        pass(SourceFormat::Matroska, seek_cs, Some(VideoEncode { fields: Some(fields), trim_us, ..video(VideoEncoder::X265) }), vec![])
    };
    let first = Fields::InverseTelecine { first_frame_us: 1_500_000 };
    let film = Fields::FilmRate { first_frame_us: 1_500_000 };
    linux(&with(film, Some(3_500_000), 197)).unwrap();
    let mut hardware = with(Fields::Deinterlace, None, 0);
    hardware.video.as_mut().unwrap().decode = hw(None);
    let cases: Vec<(PassSpec, &str)> = vec![
        // A deinterlace that seeks past its trim.
        (with(Fields::Deinterlace, Some(5_000_000), 500), codes::BOUNDS),
        // An inverse telecine that seeks without a trim.
        (with(first, None, 100), codes::SPEC),
        // A seek, counted from the source's start, past the cycle before the
        // trim: 1.5 s + 1.83 s is after 2.65115 s.
        (with(first, Some(2_834_667), 183), codes::BOUNDS),
        (with(Fields::Unknown, None, 0), codes::SPEC),
        // Film's rate: a seek without a trim, and one that may start past
        // the frame its trim starts at.
        (with(film, None, 100), codes::SPEC),
        (with(film, Some(3_500_000), 198), codes::BOUNDS),
    ];
    for (i, (spec, code)) in cases.iter().enumerate() {
        assert_eq!(linux(spec).unwrap_err().code, *code, "case {i}: {spec:?}");
    }
    assert_ne!(linux(&hardware).unwrap_err().code, "", "a field treatment decodes in software");
    // A measure is resolved by the worker before the encode is written.
    assert_eq!(linux(&with(Fields::Measure { duration_us: 60_000_000, film_rate: false }, None, 0)).unwrap_err().code, codes::SPEC);
    // A build without the treatment's filters refuses it by name.
    let without = listing(&["fieldmatch"]);
    let r = run_with(&with(first, None, 0), RELEASES[1], Os::Linux, Filters::Listed(&without)).unwrap_err();
    assert_eq!((r.code, r.filter.as_deref()), (codes::FILTER, Some("fieldmatch")));
    let without = listing(&["fps"]);
    let r = run_with(&with(film, None, 0), RELEASES[1], Os::Linux, Filters::Listed(&without)).unwrap_err();
    assert_eq!((r.code, r.filter.as_deref()), (codes::FILTER, Some("fps")));
}
