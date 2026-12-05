//! The worker's guard over arbitrary argument lists. Whatever it accepts,
//! ffmpeg must read the same way: each filter and bitstream filter text,
//! split by a model of ffmpeg's own tokenizer, gives back exactly the typed
//! filters, and no other argument names a location or carries quoting.
#![no_main]
use std::collections::HashMap;

use libfuzzer_sys::fuzz_target;
use scryer_transcode_fuzz::{parse_bsfs, parse_chain};
use scryer_transcode_link::messages::{Arg, Filter, FilterOption};
use scryer_transcode_worker::guard::{PassContext, resolve_pass};

const WORDS: &[&str] = &[
    "-f",
    "-i",
    "-vf",
    "-af",
    "-filter:1",
    "-bsf:0",
    "-hwaccel_device",
    "-init_hw_device",
    "-map",
    "-c:v",
    "-c:0",
    "-svtav1-params",
    "-ss",
    "-copyts",
    "-segment_list",
    "-segment_list_type",
    "-segment_format",
    "-avoid_negative_ts",
    "-strict",
    "matroska",
    "segment",
    "mov",
    "csv",
    "disabled",
    "copy",
    "0:1",
    "0:v:0",
    "trim",
    "atrim",
    "asetpts",
    "aresample",
    "noise",
    "start",
    "start_pts",
    "expr",
    "sample_rate",
    "drop",
    "dumpfile",
    "lt(pts,9)",
    "'",
    "\\",
    ",",
    ":",
    "=",
    "/",
    "C:\\",
    "NUL",
    "v%04d.mkv",
    "v.csv",
];
const DEVICE: &str = "/dev/dri/renderD128";

fn text(b: &[u8]) -> String {
    match b.split_first() {
        Some((0xfe, r)) => r.iter().map(|i| WORDS[*i as usize % WORDS.len()]).collect(),
        _ => String::from_utf8_lossy(b).into_owned(),
    }
}

fn filters(b: &[u8]) -> Vec<Filter> {
    b.split(|x| *x == 1)
        .map(|f| {
            let mut parts = f.split(|x| *x == 2);
            let name = text(parts.next().unwrap_or_default());
            let options = parts
                .map(|o| {
                    let (k, v) = o.split_at(o.iter().position(|x| *x == 3).unwrap_or(o.len()));
                    FilterOption { key: text(k), value: text(v.get(1..).unwrap_or_default()) }
                })
                .collect();
            Filter { name, options }
        })
        .collect()
}

fn arg(p: &[u8]) -> Arg {
    let Some((k, r)) = p.split_first() else { return Arg::Stdout };
    match k % 7 {
        0 => Arg::Lit(text(r)),
        1 => Arg::Scratch(text(r)),
        2 => Arg::Device(if r.is_empty() { "gpu0".into() } else { text(r) }),
        3 => Arg::LinkInput,
        4 => Arg::Stdout,
        5 => Arg::Filters(filters(r)),
        _ => Arg::Lit(WORDS[r.first().copied().unwrap_or(0) as usize % WORDS.len()].into()),
    }
}

fn typed(fs: &[Filter]) -> Vec<(String, Vec<(String, String)>)> {
    fs.iter().map(|f| (f.name.clone(), f.options.iter().map(|o| (o.key.clone(), o.value.clone())).collect())).collect()
}

fuzz_target!(|data: &[u8]| {
    let args: Vec<Arg> = data.split(|x| *x == 0).take(256).map(arg).collect();
    let devices = HashMap::from([("gpu0".to_string(), DEVICE.to_string())]);
    let url = "http://127.0.0.1:41234/s/3f9a0c";
    let Ok(r) = resolve_pass(&args, &PassContext { link_url: url, devices: &devices, segment_list: Some("v.csv") }) else { return };
    let mut typed_lists = args.iter().filter_map(|a| if let Arg::Filters(f) = a { Some(f.as_slice()) } else { None });
    for (i, a) in r.argv.iter().enumerate() {
        let prev = if i > 0 { r.argv[i - 1].as_str() } else { "" };
        let name = prev.split(':').next().unwrap_or(prev);
        if matches!(name, "-vf" | "-af" | "-filter" | "-bsf") {
            let want = typed(typed_lists.next().expect("a typed list for each filter option"));
            let got = if name == "-bsf" { Some(parse_bsfs(a)) } else { parse_chain(a) };
            assert_eq!(got, Some(want), "ffmpeg would read {a:?} differently");
            continue;
        }
        if a == url || a == DEVICE {
            continue;
        }
        assert!(!a.contains(['\'', '\\', '"']) && !a.starts_with('/') && !a.contains("://"), "{a:?} reached ffmpeg");
    }
});
