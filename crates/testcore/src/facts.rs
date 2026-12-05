//! Source facts a pass is composed from, parsed from ffprobe JSON. Scryer
//! gets the same facts from its own media analysis; the shapes here are what
//! the composer needs from it.

use anyhow::{Context, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// ffprobe arguments for the frame list: the first video stream's packets,
/// no decoding.
pub const FRAMES_ARGS: &[&str] =
    &["-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts,flags,pos:stream=codec_name,time_base:format=start_time", "-of", "json"];

/// ffprobe arguments for streams and format.
pub const PROBE_ARGS: &[&str] = &["-v", "error", "-show_format", "-show_streams", "-of", "json"];

/// ffprobe arguments for the audio packets the Opus resume grid is checked
/// against. `{}` is the stream index.
pub fn audio_args(stream: usize) -> Vec<String> {
    ["-v", "error", "-select_streams", &stream.to_string(), "-show_entries", "packet=pts,duration,flags", "-of", "json"].map(str::to_string).to_vec()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameList {
    pub codec: String,
    pub tb_num: i64,
    pub tb_den: i64,
    /// `format.start_time` in seconds: what `-ss` counts from.
    pub format_start_s: f64,
    /// Presentation timestamps of the frames the decoder puts out, in stream
    /// ticks, sorted. Packets the demuxer flags as discarded (`D`: frames an
    /// MP4 edit list cuts) are left out: they are decoded for reference but
    /// never output, so no segment starts with one.
    pub pts: Vec<i64>,
    /// Key packets' timestamps in ticks, sorted (discarded ones included: a
    /// seek can land on them).
    pub key_pts: Vec<i64>,
}

impl FrameList {
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let v: Value = serde_json::from_str(text).context("frames json")?;
        let s = &v["streams"][0];
        let (tb_num, tb_den) = ratio(s["time_base"].as_str().ok_or_else(|| anyhow!("time_base"))?)?;
        let packets = v["packets"].as_array().ok_or_else(|| anyhow!("packets"))?;
        let flag = |p: &Value, i: usize, c: char| p["flags"].as_str().and_then(|f| f.chars().nth(i)) == Some(c);
        let mut pts: Vec<i64> = packets.iter().filter(|p| !flag(p, 1, 'D')).filter_map(|p| p["pts"].as_i64()).collect();
        pts.sort_unstable();
        let mut key_pts: Vec<i64> = packets.iter().filter(|p| flag(p, 0, 'K')).filter_map(|p| p["pts"].as_i64()).collect();
        key_pts.sort_unstable();
        Ok(Self {
            codec: s["codec_name"].as_str().unwrap_or_default().to_string(),
            tb_num,
            tb_den,
            format_start_s: num(&v["format"]["start_time"]).unwrap_or(0.0),
            pts,
            key_pts,
        })
    }

    pub fn seconds(&self, ticks: i64) -> f64 {
        ticks as f64 * self.tb_num as f64 / self.tb_den as f64
    }

    /// Key frames in source seconds.
    pub fn key_seconds(&self) -> Vec<f64> {
        self.key_pts.iter().map(|p| self.seconds(*p)).collect()
    }
}

pub(crate) fn num(v: &Value) -> Option<f64> {
    v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_f64())
}

pub(crate) fn ratio(s: &str) -> anyhow::Result<(i64, i64)> {
    let (a, b) = s.split_once('/').ok_or_else(|| anyhow!("ratio {s}"))?;
    let (a, b): (i64, i64) = (a.parse()?, b.parse()?);
    if a <= 0 || b <= 0 {
        return Err(anyhow!("ratio {s}"));
    }
    Ok((a, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discarded_frames_are_not_output_frames() {
        let j = r#"{"streams":[{"codec_name":"h264","time_base":"1/12800"}],"format":{"start_time":"-1.520000"},
            "packets":[{"pts":-19456,"flags":"KD_"},{"pts":-18944,"flags":"_D_"},{"pts":0,"flags":"___"},{"pts":512,"flags":"K__"}]}"#;
        let f = FrameList::parse(j).unwrap();
        assert_eq!(f.pts, vec![0, 512]);
        assert_eq!(f.key_pts, vec![-19456, 512]);
    }
}
