//! The video frame a disc's menu page is drawn over, decoded to RGBA at the
//! page's size on ffmpeg's standard output.
//!
//! The frame is the one [`menu_text`](crate::menu_text) reads the painted
//! words of: the first at or after a time from its clip's first, its fields
//! made into a picture. The clip is a file on the worker's disk, decoded from
//! its start; [`MAX_MENU_FRAME_MS`] bounds how far in the frame is, and the
//! caller's deadline how long that takes.

use crate::menu_text::MAX_MENU_FRAME_MS;
use crate::translate::tonemap_chain;
use crate::{
    Codecs, Command, Input, PassContext, Refusal, SHOWN_SOURCE, STILL_MUXERS, STILL_PART_ENCODER, Source, Tonemap, TonemapSource, Written, codes,
};

/// The largest side of a menu frame, as a menu page's.
pub const MAX_MENU_FRAME_SIDE: u16 = 4096;
/// The filters [`translate_menu_frame`] writes, without a tone map's.
pub const MENU_FRAME_PICTURE_FILTERS: [&str; 4] = ["bwdif", "trim", "scale", "format"];
/// Those of a tone map.
pub const MENU_FRAME_TONEMAP_FILTERS: [&str; 3] = ["zscale", "tonemap", "sidedata"];

/// The matrix the frame's colours are read with. A disc's video need not say;
/// it is the one its standard has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameMatrix {
    /// Standard definition.
    Bt601,
    /// High definition, and what a tone map makes.
    Bt709,
}

impl FrameMatrix {
    fn name(self) -> &'static str {
        match self {
            Self::Bt601 => "bt601",
            Self::Bt709 => "bt709",
        }
    }
}

/// One frame of a clip, as a page's picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuFrameRead {
    /// What the clip is read as; its seek and its probe limits are not used.
    pub source: Source,
    /// The frame's time from the clip's first, at most [`MAX_MENU_FRAME_MS`].
    pub time_ms: u32,
    /// The size it is given, each side 1 to [`MAX_MENU_FRAME_SIDE`].
    pub width: u16,
    pub height: u16,
    pub matrix: FrameMatrix,
    /// Set for a clip that is HDR.
    pub tonemap: Option<Tonemap>,
}

impl MenuFrameRead {
    /// How many bytes the frame is: four a pixel, row by row from the top.
    pub fn length(&self) -> usize {
        usize::from(self.width) * usize::from(self.height) * 4
    }
}

/// The command that writes the frame to standard output. The input is a file;
/// `muxers` is the ffmpeg's listing of them, when it was read.
pub fn translate_menu_frame(read: &MenuFrameRead, ctx: &PassContext<'_>, muxers: Option<&[String]>) -> Result<Command, Refusal> {
    let refuse = |code, detail: String| Err(Refusal::new(code, detail));
    let sides = 1..=MAX_MENU_FRAME_SIDE;
    if !sides.contains(&read.width) || !sides.contains(&read.height) || read.time_ms > MAX_MENU_FRAME_MS {
        return refuse(codes::BOUNDS, format!("a menu frame of {}x{} at {} ms", read.width, read.height, read.time_ms));
    }
    let Some(demuxer) = read.source.format.demuxer() else {
        return refuse(codes::FORMAT, "a menu clip's format this worker does not know".into());
    };
    match read.tonemap.map(|tonemap| tonemap.source) {
        None | Some(TonemapSource::Pq | TonemapSource::Hlg) => {}
        Some(TonemapSource::DolbyVisionProfile5 | TonemapSource::Unknown) => {
            return refuse(codes::TONEMAP, "a menu's HDR frame of a kind this worker does not tone map".into());
        }
    }
    let tonemap_filters: &[&str] = if read.tonemap.is_some() { &MENU_FRAME_TONEMAP_FILTERS } else { &[] };
    if let Some(missing) = MENU_FRAME_PICTURE_FILTERS.iter().chain(tonemap_filters).find(|name| ctx.filters.has(name) == Some(false)) {
        return Err(Refusal::new(codes::FILTER, format!("a menu's frame needs the {missing} filter, which this ffmpeg does not list")).with_filter(missing));
    }
    let muxer = STILL_MUXERS[0];
    if muxers.is_some_and(|listed| !listed.iter().any(|name| name == muxer)) {
        return refuse(codes::MUXER, format!("this ffmpeg has no {muxer} muxer, which a menu's frame is written with"));
    }
    let Input::File(path) = ctx.input else {
        return refuse(codes::SPEC, "a menu's frame is read from a file".into());
    };
    let mut argv: Vec<String> = ["-nostdin", "-hide_banner", "-loglevel", "error", "-f", demuxer].map(str::to_owned).into();
    if let Some(codec) = read.source.video_codec {
        let Some(name) = codec.decoder() else {
            return refuse(codes::FORMAT, "a menu clip's video codec this worker does not know".into());
        };
        if !ctx.decoders.lists(name) {
            let known = if ctx.decoders == Codecs::Unknown { "whose listing was not read" } else { "which this ffmpeg does not list" };
            return refuse(codes::VIDEO_DECODER, format!("reading a menu clip needs the {name} decoder, {known}"));
        }
        argv.extend(["-c:v", name].map(str::to_owned));
    }
    argv.extend(["-protocol_whitelist", "file", "-i"].map(str::to_owned));
    let source_at = argv.len();
    argv.push(format!("file:{path}"));
    let mut chain = vec![
        "bwdif=mode=send_frame:deint=interlaced".to_owned(),
        format!("trim=start={}.{:03}", read.time_ms / 1000, read.time_ms % 1000),
        "trim=end_frame=1".into(),
    ];
    let matrix = match &read.tonemap {
        Some(tonemap) => {
            chain.extend(tonemap_chain(tonemap));
            FrameMatrix::Bt709
        }
        None => read.matrix,
    };
    chain.push(format!("scale=w={}:h={}:flags=lanczos+accurate_rnd+full_chroma_int:in_color_matrix={}", read.width, read.height, matrix.name()));
    chain.push("format=pix_fmts=rgba".into());
    argv.extend(["-map", "0:V:0", "-an", "-sn", "-dn", "-fps_mode", "passthrough", "-vf"].map(str::to_owned));
    argv.push(chain.join(","));
    argv.extend(["-frames:v", "1", "-c:v", STILL_PART_ENCODER, "-f", muxer, "-update", "1", "pipe:1"].map(str::to_owned));
    let mut shown = argv.clone();
    shown[source_at] = SHOWN_SOURCE.to_owned();
    let written = vec![Written::None; argv.len()];
    Ok(Command { argv, shown, stdout: false, segment_list: None, attachments: false, written })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::{Filters, InputVideoCodec, SourceFormat, TonemapSource};

    fn read() -> MenuFrameRead {
        let source = Source { format: SourceFormat::Mpeg, seek_cs: 0, probe: None, video_codec: Some(InputVideoCodec::Mpeg2video) };
        MenuFrameRead { source, time_ms: 12_040, width: 720, height: 480, matrix: FrameMatrix::Bt601, tonemap: None }
    }

    fn translate(read: &MenuFrameRead, filters: Filters<'_>, decoders: &[String], muxers: Option<&[String]>) -> Result<Command, Refusal> {
        let ctx = PassContext {
            input: Input::File("/scratch/clip"),
            devices: &HashMap::new(),
            filters,
            decoders: Codecs::Listed(decoders),
            encoders: Codecs::Unknown,
            fork: None,
        };
        translate_menu_frame(read, &ctx, muxers)
    }

    #[test]
    fn a_frame_is_one_decoded_picture_of_the_pages_size() {
        let mpeg2 = ["mpeg2video".to_owned()];
        let command = translate(&read(), Filters::Unknown, &mpeg2, None).unwrap();
        assert_eq!(
            command.shown.join(" "),
            "-nostdin -hide_banner -loglevel error -f mpeg -c:v mpeg2video -protocol_whitelist file -i <source> -map 0:V:0 -an -sn -dn \
             -fps_mode passthrough -vf bwdif=mode=send_frame:deint=interlaced,trim=start=12.040,trim=end_frame=1,\
             scale=w=720:h=480:flags=lanczos+accurate_rnd+full_chroma_int:in_color_matrix=bt601,format=pix_fmts=rgba \
             -frames:v 1 -c:v rawvideo -f image2 -update 1 pipe:1"
        );
        assert!(command.argv.contains(&"file:/scratch/clip".to_owned()));
        assert_eq!((command.argv.len(), command.written.len()), (command.shown.len(), command.shown.len()));
        assert_eq!(read().length(), 720 * 480 * 4);
    }

    #[test]
    fn what_ffmpeg_cannot_do_and_what_is_past_a_bound_is_refused() {
        let mpeg2 = ["mpeg2video".to_owned()];
        let code = |read: MenuFrameRead, filters, decoders, muxers| translate(&read, filters, decoders, muxers).unwrap_err().code;
        for past in [
            MenuFrameRead { width: 0, ..read() },
            MenuFrameRead { height: MAX_MENU_FRAME_SIDE + 1, ..read() },
            MenuFrameRead { time_ms: MAX_MENU_FRAME_MS + 1, ..read() },
        ] {
            assert_eq!(code(past, Filters::Unknown, &mpeg2, None), codes::BOUNDS);
        }
        assert_eq!(code(read(), Filters::Listed(&[]), &mpeg2, None), codes::FILTER);
        assert_eq!(code(read(), Filters::Unknown, &[], None), codes::VIDEO_DECODER);
        assert_eq!(code(read(), Filters::Unknown, &mpeg2, Some(&[])), codes::MUXER);
        let hdr = |source| MenuFrameRead { tonemap: Some(Tonemap { source, peak_nits: None }), ..read() };
        assert_eq!(code(hdr(TonemapSource::DolbyVisionProfile5), Filters::Unknown, &mpeg2, None), codes::TONEMAP);
        let without = MENU_FRAME_PICTURE_FILTERS.map(str::to_owned);
        let refusal = translate(&hdr(TonemapSource::Pq), Filters::Listed(&without), &mpeg2, None).unwrap_err();
        assert_eq!((refusal.code, refusal.filter.as_deref()), (codes::FILTER, Some("zscale")));
        translate(&read(), Filters::Listed(&without), &mpeg2, None).unwrap();
    }

    /// An HDR frame is made SDR before it is scaled, and is then BT.709.
    #[test]
    fn an_hdr_frame_is_tone_mapped() {
        let mpeg2 = ["mpeg2video".to_owned()];
        for (source, transfer) in [(TonemapSource::Pq, "smpte2084"), (TonemapSource::Hlg, "arib-std-b67")] {
            let hdr = MenuFrameRead { tonemap: Some(Tonemap { source, peak_nits: None }), ..read() };
            let shown = translate(&hdr, Filters::Unknown, &mpeg2, None).unwrap().shown.join(" ");
            let (before, after) = shown.split_once("trim=end_frame=1,zscale=").unwrap();
            assert!(before.contains("bwdif") && after.starts_with(&format!("transferin={transfer}")), "{shown}");
            assert!(after.contains("tonemap=tonemap=mobius") && after.contains("in_color_matrix=bt709"), "{shown}");
        }
    }
}
