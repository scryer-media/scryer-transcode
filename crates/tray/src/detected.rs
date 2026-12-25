//! What the worker found this machine can do, in words. The worker probed
//! it; this only says it.

use scryer_transcode_link::checkin::{GpuVendor, ProbeFailure, ProbeKind};
use scryer_transcode_link::control::{Detected, DetectedCodec, Feature, FeatureState, HardwareFacts};
use scryer_transcode_link::messages::HwFamily;

use crate::page::Fact;
use crate::words::{Words, fill};

/// The hardware and software encoders, hardware decoding and what else
/// ffmpeg does.
pub fn facts(found: &Detected, w: &Words) -> Vec<Fact> {
    let mut facts = Vec::new();
    let mut fact = |name: &str, value: String| facts.push(Fact { name: name.to_string(), value });
    let or_none = |lines: Vec<String>| if lines.is_empty() { w.none_found.clone() } else { lines.join("\n") };
    let of = |kind| found.hardware.iter().filter(move |h| h.kind == kind);

    fact(&w.hardware_encoders, or_none(by_device(of(ProbeKind::Encode).filter(|h| h.passed()).map(|h| (h, encoder(h, w))))));
    let refused = of(ProbeKind::Encode).filter_map(|h| Some((h, codec(h), h.failure?)));
    let shallow = of(ProbeKind::Encode).filter(|h| h.passed()).filter_map(|h| Some((h, format!("{} {}", codec(h), bits(&[10], w)), h.ten_bit_failure?)));
    let refused = by_reason(refused.chain(shallow), w);
    if !refused.is_empty() {
        fact(&w.refused_encoders, refused.join("\n"));
    }
    fact(&w.software_encoders, if found.software_encoders.is_empty() { w.none_found.clone() } else { found.software_encoders.join(", ") });
    fact(&w.hardware_decoders, or_none(by_device(of(ProbeKind::Decode).filter(|h| h.passed()).map(|h| (h, codec(h))))));
    let refused = by_reason(of(ProbeKind::Decode).filter_map(|h| Some((h, codec(h), h.failure?))), w);
    if !refused.is_empty() {
        fact(&w.refused_decoders, refused.join("\n"));
    }
    for f in &found.features {
        let name = match f.feature {
            Feature::ToneMapping => &w.tone_mapping,
            Feature::TextRecognition => &w.text_recognition,
            Feature::DiscMenus => &w.disc_menus,
            Feature::Unknown => continue,
        };
        let state = match f.state {
            FeatureState::Available => &w.can,
            FeatureState::Missing => &w.cannot,
            FeatureState::Unknown => &w.not_checked,
        };
        fact(name, state.clone());
    }
    facts
}

/// What stands beside "use only hardware encoders": what it would leave.
pub fn hardware_hint(found: &Detected, w: &Words) -> String {
    let mut codecs: Vec<String> = Vec::new();
    for h in found.hardware.iter().filter(|h| h.kind == ProbeKind::Encode && h.passed()) {
        let codec = codec(h);
        if !codecs.contains(&codec) {
            codecs.push(codec);
        }
    }
    if codecs.is_empty() { w.no_hardware_here.clone() } else { fill(&w.hardware_here, "codecs", &codecs.join(", ")) }
}

/// A line for each device: its name, then what it does.
fn by_device<'a>(found: impl Iterator<Item = (&'a HardwareFacts, String)>) -> Vec<String> {
    let mut lines: Vec<(String, String)> = Vec::new();
    for (h, what) in found {
        add(&mut lines, device(h), &what);
    }
    lines.into_iter().map(|(device, codecs)| format!("{device}: {codecs}")).collect()
}

/// A line for each device and reason it refused something for.
fn by_reason<'a>(refused: impl Iterator<Item = (&'a HardwareFacts, String, ProbeFailure)>, w: &Words) -> Vec<String> {
    let mut lines: Vec<((String, ProbeFailure), String)> = Vec::new();
    for (h, what, why) in refused {
        add(&mut lines, (device(h), why), &what);
    }
    lines.into_iter().map(|((device, why), codecs)| format!("{device}: {codecs} ({})", reason(why, w))).collect()
}

/// Lists are as short as the worker's probes: at most 128.
fn add<K: PartialEq>(lines: &mut Vec<(K, String)>, key: K, what: &str) {
    match lines.iter_mut().find(|(k, _)| *k == key) {
        Some((_, all)) => {
            all.push_str(", ");
            all.push_str(what);
        }
        None => lines.push((key, what.to_string())),
    }
}

fn encoder(h: &HardwareFacts, w: &Words) -> String {
    if h.bit_depths.is_empty() { codec(h) } else { format!("{} {}", codec(h), bits(&h.bit_depths, w)) }
}

fn bits(depths: &[u8], w: &Words) -> String {
    fill(&w.bits, "bits", &depths.iter().map(u8::to_string).collect::<Vec<_>>().join("/"))
}

fn codec(h: &HardwareFacts) -> String {
    match h.codec {
        DetectedCodec::Av1 => "AV1".into(),
        DetectedCodec::Hevc => "HEVC".into(),
        DetectedCodec::H264 => "H.264".into(),
        DetectedCodec::Unknown => h.name.clone(),
    }
}

/// `VAAPI (Intel, gpu0)`. The names of makers and their technologies are the
/// same in every language.
fn device(h: &HardwareFacts) -> String {
    let family = match h.family {
        HwFamily::Vaapi => "VAAPI",
        HwFamily::Qsv => "Quick Sync",
        HwFamily::Nvenc => "NVENC",
        HwFamily::Videotoolbox => "VideoToolbox",
        HwFamily::Vulkan => "Vulkan",
        HwFamily::Amf => "AMF",
        HwFamily::Unknown => &h.name,
    };
    let vendor = match h.vendor {
        GpuVendor::Intel => Some("Intel"),
        GpuVendor::Amd => Some("AMD"),
        GpuVendor::Nvidia => Some("NVIDIA"),
        GpuVendor::Apple => Some("Apple"),
        GpuVendor::Qualcomm => Some("Qualcomm"),
        GpuVendor::Arm => Some("Arm"),
        GpuVendor::Virtio => Some("VirtIO"),
        GpuVendor::Unknown => None,
    };
    let on: Vec<&str> = vendor.into_iter().chain(h.device.as_deref()).collect();
    if on.is_empty() { family.to_string() } else { format!("{family} ({})", on.join(", ")) }
}

fn reason(why: ProbeFailure, w: &Words) -> &str {
    match why {
        ProbeFailure::DeviceMissing => &w.probe_no_device,
        ProbeFailure::SpawnFailed => &w.probe_not_started,
        ProbeFailure::ExitedNonZero => &w.probe_failed,
        ProbeFailure::Timeout => &w.probe_slow,
        ProbeFailure::NoOutput => &w.probe_empty,
        ProbeFailure::Unknown => &w.probe_unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::words::Locale;
    use scryer_transcode_link::control::FeatureFacts;

    fn hardware(kind: ProbeKind, codec: DetectedCodec, family: HwFamily, vendor: GpuVendor, failure: Option<ProbeFailure>) -> HardwareFacts {
        HardwareFacts { kind, codec, name: "synthetic".into(), family, device: None, vendor, bit_depths: vec![], failure, ten_bit_failure: None }
    }

    fn value<'a>(facts: &'a [Fact], name: &str) -> Option<&'a str> {
        facts.iter().find(|f| f.name == name).map(|f| f.value.as_str())
    }

    #[test]
    fn encoders_are_listed_by_device_with_what_was_refused_and_why() {
        let w = Locale::En.words().unwrap();
        let encode = |codec, family, vendor, failure| hardware(ProbeKind::Encode, codec, family, vendor, failure);
        let mut hevc = encode(DetectedCodec::Hevc, HwFamily::Videotoolbox, GpuVendor::Apple, None);
        hevc.bit_depths = vec![8, 10];
        let mut h264 = encode(DetectedCodec::H264, HwFamily::Videotoolbox, GpuVendor::Apple, None);
        (h264.bit_depths, h264.ten_bit_failure) = (vec![8], Some(ProbeFailure::Timeout));
        let missing = Some(ProbeFailure::DeviceMissing);
        let found = Detected {
            hardware: vec![
                hevc,
                h264,
                encode(DetectedCodec::Av1, HwFamily::Nvenc, GpuVendor::Unknown, missing),
                encode(DetectedCodec::Hevc, HwFamily::Nvenc, GpuVendor::Unknown, missing),
                hardware(ProbeKind::Decode, DetectedCodec::Av1, HwFamily::Videotoolbox, GpuVendor::Apple, Some(ProbeFailure::NoOutput)),
            ],
            software_encoders: vec!["libsvtav1".into(), "libopus".into()],
            features: vec![FeatureFacts { feature: Feature::ToneMapping, state: FeatureState::Available }],
        };
        let facts = facts(&found, &w);
        assert_eq!(value(&facts, &w.hardware_encoders), Some("VideoToolbox (Apple): HEVC 8/10-bit, H.264 8-bit"));
        let refused = format!("NVENC: AV1, HEVC ({})\nVideoToolbox (Apple): H.264 10-bit ({})", w.probe_no_device, w.probe_slow);
        assert_eq!(value(&facts, &w.refused_encoders), Some(refused.as_str()));
        assert_eq!(value(&facts, &w.software_encoders), Some("libsvtav1, libopus"));
        assert_eq!(value(&facts, &w.hardware_decoders), Some(w.none_found.as_str()));
        assert_eq!(value(&facts, &w.refused_decoders), Some(format!("VideoToolbox (Apple): AV1 ({})", w.probe_empty).as_str()));
        assert_eq!(value(&facts, &w.tone_mapping), Some(w.can.as_str()));
        assert_eq!(hardware_hint(&found, &w), fill(&w.hardware_here, "codecs", "HEVC, H.264"));
    }

    #[test]
    fn a_machine_with_no_hardware_encoder_says_so_beside_the_choice() {
        let w = Locale::En.words().unwrap();
        let decodes = hardware(ProbeKind::Decode, DetectedCodec::Hevc, HwFamily::Vaapi, GpuVendor::Intel, None);
        let refused = hardware(ProbeKind::Encode, DetectedCodec::Hevc, HwFamily::Vaapi, GpuVendor::Intel, Some(ProbeFailure::ExitedNonZero));
        for hardware in [vec![], vec![decodes, refused]] {
            let found = Detected { hardware, ..Detected::default() };
            assert_eq!(hardware_hint(&found, &w), w.no_hardware_here);
            assert_eq!(value(&facts(&found, &w), &w.hardware_encoders), Some(w.none_found.as_str()));
        }
    }
}
