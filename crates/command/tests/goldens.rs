//! Each pass translated for every release line and OS. The literals under
//! `OLD_*` are the argv the string composer wrote for the same passes; the
//! translator writes them byte for byte, with the log level added.

use std::collections::HashMap;

use scryer_transcode_command::*;

const URL: &str = "http://127.0.0.1:41234/s/3f9a0c";
const DEVICE: &str = "/dev/dri/renderD128";
const RELEASES: [FfmpegRelease; 2] = [FfmpegRelease { major: 8, minor: 1 }, FfmpegRelease { major: 9, minor: 1 }];
const OSES: [Os; 3] = [Os::Linux, Os::Macos, Os::Windows];

fn devices() -> HashMap<String, String> {
    HashMap::from([("gpu0".to_string(), DEVICE.to_string())])
}

fn run(spec: &PassSpec, release: FfmpegRelease, os: Os) -> Result<Command, Refusal> {
    let d = devices();
    translate(spec, &Dialect::for_build(Some(release), os).unwrap(), &PassContext { input: Input::Link(URL), devices: &d })
}

fn linux(spec: &PassSpec) -> Result<Command, Refusal> {
    run(spec, RELEASES[1], Os::Linux)
}

fn video(encoder: VideoEncoder) -> VideoEncode {
    VideoEncode {
        encoder,
        decode: Decode::Software,
        rate: None,
        preset: None,
        tune: None,
        film_grain: None,
        key_interval: None,
        colour: None,
        hdr: None,
        trim_us: None,
        key_frames_us: vec![],
        cuts_us: vec![],
        first_segment: 0,
    }
}

fn hw(device: Option<&str>) -> Decode {
    Decode::Hardware { device: device.map(str::to_string) }
}

fn copy(stream: u32, drop_before: Option<i64>) -> SideTrack {
    SideTrack::Copy { stream, drop_before }
}

const GRID: ResumeGrid = ResumeGrid { spacing: 1536, frame: 1536, key_offset: -256, first_sample: 0 };

fn pass(format: SourceFormat, seek_cs: u32, video: Option<VideoEncode>, tracks: Vec<SideTrack>) -> PassSpec {
    PassSpec { source: Source { format, seek_cs }, video, tracks }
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
                ..video(HevcVaapi)
            }),
            vec![
                copy(1, Some(3968)),
                SideTrack::Opus { stream: 1, channels: 2, bits_per_second: 160_000, resume: Some(GRID), trim_samples: Some(67200), preroll_packets: 50 },
                copy(3, Some(4000)),
            ],
        ),
        'c' => pass(
            SourceFormat::Mpegts,
            0,
            None,
            vec![
                copy(0, None),
                SideTrack::Opus { stream: 1, channels: 2, bits_per_second: 160_000, resume: None, trim_samples: None, preroll_packets: 0 },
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
                SideTrack::Opus { stream: 1, channels: 2, bits_per_second: 160_000, resume: Some(GRID), trim_samples: Some(0), preroll_packets: 30 },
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
    "0:v:0",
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
    "0:v:0",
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
    "0:v:0",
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
    "0:v:0",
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
    "0:v:0",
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
    "0:v:0",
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
    "0:v:0",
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
    "-f",
    "matroska",
    "pipe:1",
];

/// The old argv with the log level after `-nostdin -n`. Case e's old argv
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
    v.splice(2..2, ["-loglevel".to_string(), "level+info".to_string()]);
    if name == 'e' {
        let side = ["-strict", "experimental", "-avoid_negative_ts", "disabled", "-f", "matroska", "pipe:1"];
        assert!(v.ends_with(&side.map(String::from)));
        v.truncate(v.len() - side.len());
    }
    v
}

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
            let Ok(link) = translate(&spec, &dialect, &PassContext { input: Input::Link(URL), devices: &d }) else { continue };
            let file = translate(&spec, &dialect, &PassContext { input: Input::File(path), devices: &d }).unwrap();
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
            "-color_primaries",
            "bt2020",
            "-color_trc",
            "smpte2084",
            "-colorspace",
            "bt2020nc",
            "-color_range",
            "tv",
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
            "-color_primaries",
            "bt709",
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

#[test]
fn no_pass_names_an_h264_encoder() {
    let mut specs: Vec<PassSpec> = CASES.map(case).into();
    for e in VideoEncoder::ALL {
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
        pass(SourceFormat::Matroska, 0, None, vec![SideTrack::Opus { stream: 1, channels, bits_per_second, resume, trim_samples: None, preroll_packets: 0 }])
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
