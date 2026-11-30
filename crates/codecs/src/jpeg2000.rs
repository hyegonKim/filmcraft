//! Intra-frame JPEG 2000 Part 1 (ITU-T T.800) in Matroska, Motion JPEG 2000 and MXF.

use filmcraft_frame::VideoFrame;
use filmcraft_isobmff::SampleEntry;
use openjp2::{AlphaMode, ColorSpace, DecodeOptions, Decoder as OpenJpegDecoder, Format, OutputFormat};

use crate::{CodecError, DecodedFrame, Result, VideoDecoder};

/// Matroska Codec Mappings §V_JPEG2000: one JPEG 2000 image per Block.
pub const MATROSKA_CODEC_ID: &str = "V_JPEG2000";
/// Limit the working memory of the spatial transform, including up to an 8K frame.
pub const MAX_PIXELS: u64 = 40_000_000;

pub(crate) fn factory(entry: &SampleEntry) -> Option<Result<Box<dyn VideoDecoder>>> {
    if entry.format.0 != *b"mjp2" {
        return None;
    }
    let dims = entry.video.as_ref().map(|v| (u32::from(v.width), u32::from(v.height)));
    Some(Ok(Box::new(Decoder { dims })))
}

struct Decoder {
    dims: Option<(u32, u32)>,
}

impl VideoDecoder for Decoder {
    fn decode(&mut self, sample: &[u8], pts: i64) -> Result<Vec<DecodedFrame>> {
        let decode_error = |e| CodecError::Decode(format!("JPEG 2000: {e}"));
        let info = OpenJpegDecoder::inspect(sample, Format::Auto).map_err(decode_error)?;
        let (w, h) = (info.width, info.height);
        let pixels = u64::from(w) * u64::from(h);
        if pixels == 0 || pixels > MAX_PIXELS || self.dims.is_some_and(|size| size != (w, h)) {
            return Err(CodecError::Decode("JPEG 2000 dimensions exceed the decode bound or differ from the track".into()));
        }
        let output = match (info.color_space, info.components.as_slice()) {
            (ColorSpace::Greyscale | ColorSpace::Unknown, [_]) => OutputFormat::Gray8 { channel: 0 },
            (ColorSpace::Srgb | ColorSpace::Unknown, [_, _, _]) => OutputFormat::Rgba8 { alpha: AlphaMode::Opaque },
            _ => return Err(CodecError::Unsupported("JPEG 2000 playback requires grayscale or RGB".into())),
        };
        if info.components.iter().any(|c| c.precision != 8 || c.signed || c.dx != 1 || c.dy != 1) {
            return Err(CodecError::Unsupported("JPEG 2000 playback requires full-resolution unsigned 8-bit components".into()));
        }
        let image = OpenJpegDecoder::decode_to_u8(sample, DecodeOptions { output, ..Default::default() }).map_err(decode_error)?;
        let rgba = if matches!(output, OutputFormat::Gray8 { .. }) { image.pixels.into_iter().flat_map(|g| [g, g, g, 255]).collect() } else { image.pixels };
        if (image.width, image.height) != (w, h) || rgba.len() != pixels as usize * 4 {
            return Err(CodecError::Decode("incomplete JPEG 2000 picture".into()));
        }
        Ok(vec![DecodedFrame { pts, frame: VideoFrame::rgba8(w, h, rgba), draft: false }])
    }
    fn flush(&mut self) -> Vec<DecodedFrame> {
        Vec::new()
    }
    fn reset(&mut self) {}
    fn name(&self) -> &str {
        "JPEG 2000"
    }
    fn intra_only(&self) -> bool {
        true
    }
}

/// Bound each wrapped codestream before allocating the container packet.
pub(crate) const MAX_MXF_PACKET_BYTES: u64 = 256 << 20;

#[derive(Clone, Copy)]
pub(crate) enum MxfLayout {
    Rgb8,
    Yuv(filmcraft_frame::Chroma),
}

pub(crate) fn mxf_layout(track: &craft_media::mxf::EssenceTrack) -> Option<MxfLayout> {
    use craft_media::mxf::Wrapping;
    use filmcraft_frame::Chroma;

    let picture = track.picture.as_ref()?;
    if track.wrapping != Wrapping::Frame || picture.frame_layout != 0 || picture.alpha_depth != 0 {
        return None;
    }
    if picture.rgba {
        return matches!(picture.component_depth, 0 | 8).then_some(MxfLayout::Rgb8);
    }
    if !(8..=16).contains(&picture.component_depth) {
        return None;
    }
    let chroma = match (picture.horizontal_subsampling, picture.vertical_subsampling) {
        (2, 2) => Chroma::C420,
        (2, 1) => Chroma::C422,
        (1, 1) => Chroma::C444,
        _ => return None,
    };
    Some(MxfLayout::Yuv(chroma))
}

pub(crate) fn mxf_decoder(track: &craft_media::mxf::EssenceTrack, info: &filmcraft_media::VideoStreamInfo) -> Result<Box<dyn VideoDecoder>> {
    let layout = mxf_layout(track).ok_or_else(|| CodecError::Unsupported("unsupported JPEG 2000 MXF picture descriptor".into()))?;
    let dims = (info.width, info.height);
    match layout {
        MxfLayout::Rgb8 => Ok(Box::new(Decoder { dims: Some(dims) })),
        MxfLayout::Yuv(chroma) => {
            let bits = track.picture.as_ref().map_or(0, |p| p.component_depth) as u8;
            Ok(Box::new(MxfYuvDecoder { dims, chroma, bits, color: info.color, par: info.par }))
        }
    }
}

struct MxfYuvDecoder {
    dims: (u32, u32),
    chroma: filmcraft_frame::Chroma,
    bits: u8,
    color: filmcraft_color::ColorInfo,
    par: (u32, u32),
}

impl VideoDecoder for MxfYuvDecoder {
    fn decode(&mut self, sample: &[u8], pts: i64) -> Result<Vec<DecodedFrame>> {
        use filmcraft_frame::PixelData;
        use filmcraft_time::Tick;
        use std::sync::Arc;

        let decode_error = |e| CodecError::Decode(format!("JPEG 2000 MXF: {e}"));
        let (w, h) = self.dims;
        let pixels = u64::from(w) * u64::from(h);
        if pixels == 0 || pixels > MAX_PIXELS || sample.len() as u64 > MAX_MXF_PACKET_BYTES {
            return Err(CodecError::Decode("JPEG 2000 MXF frame exceeds the decode bounds".into()));
        }
        let info = OpenJpegDecoder::inspect(sample, Format::J2k).map_err(decode_error)?;
        let (sx, sy) = self.chroma.shifts();
        let chroma = (1 << sx, 1 << sy);
        let steps = [(1, 1), chroma, chroma];
        if (info.width, info.height) != self.dims || info.components.len() != 3 {
            return Err(CodecError::Decode("JPEG 2000 MXF geometry differs from the picture descriptor".into()));
        }
        for (component, (dx, dy)) in info.components.iter().zip(steps) {
            if (component.dx, component.dy, component.precision, component.signed) != (dx, dy, self.bits, false)
                || (component.width, component.height) != (w.div_ceil(dx), h.div_ceil(dy))
            {
                return Err(CodecError::Decode("JPEG 2000 MXF component layout differs from the picture descriptor".into()));
            }
        }
        let image = OpenJpegDecoder::new(Format::J2k).map_err(decode_error)?.decode_slice(sample).map_err(decode_error)?;
        let planes: [openjp2::ImageComponent; 3] =
            image.components.try_into().map_err(|_| CodecError::Decode("JPEG 2000 MXF decoder did not return three planes".into()))?;
        if (image.width, image.height, image.x0, image.y0) != (w, h, 0, 0)
            || planes.iter().zip(steps).any(|(p, (dx, dy))| p.data.len() as u64 != u64::from(w.div_ceil(dx)) * u64::from(h.div_ceil(dy)))
        {
            return Err(CodecError::Decode("incomplete JPEG 2000 MXF planes or unsupported image origin".into()));
        }
        let data = if self.bits == 8 {
            PixelData::Yuv8 { planes: planes.map(|p| Arc::new(p.data.into_iter().map(|s| s.clamp(0, 255) as u8).collect())), chroma: self.chroma, alpha: None }
        } else {
            let max = (1 << self.bits) - 1;
            PixelData::Yuv16 {
                planes: planes.map(|p| Arc::new(p.data.into_iter().map(|s| s.clamp(0, max) as u16).collect())),
                chroma: self.chroma,
                bits: u32::from(self.bits),
                alpha: None,
            }
        };
        let frame = VideoFrame { width: w, height: h, data, color: self.color, par: self.par, pts: Tick::ZERO };
        Ok(vec![DecodedFrame { pts, frame, draft: false }])
    }
    fn flush(&mut self) -> Vec<DecodedFrame> {
        Vec::new()
    }
    fn reset(&mut self) {}
    fn name(&self) -> &str {
        "JPEG 2000"
    }
    fn intra_only(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use filmcraft_frame::{Chroma, PixelData};
    use filmcraft_media::FrameRequest;
    use filmcraft_time::FrameRate;

    #[test]
    fn independently_wrapped_mxf_matches_reference_pixels_after_seeking() {
        let Some(dir) = std::env::var_os("FILMCRAFT_JPEG2000_MXF_ORACLES").map(std::path::PathBuf::from) else { return };
        let pixels = 128 * 96;
        for (base, suffix, sample_size) in [("reference-422-10", "yuv", 4), ("reference-rgb8", "rgb", 3)] {
            let mxf = dir.join(format!("{base}.mxf"));
            let raw = std::fs::read(dir.join(format!("{base}.{suffix}"))).unwrap();
            let clip = crate::open_bytes(mxf.to_str().unwrap(), std::fs::read(&mxf).unwrap().into()).unwrap();
            let info = clip.info().video.as_ref().unwrap();
            assert_eq!((info.width, info.height, info.codec.as_str()), (128, 96, "JPEG 2000"));
            let frame_bytes = sample_size * pixels;
            assert_eq!(raw.len(), 4 * frame_bytes);
            for i in [3, 0, 2, 1] {
                let picture = clip.video_frame(FrameRequest::full(FrameRate::FPS_25.tick_of(i))).unwrap();
                let start = i as usize * frame_bytes;
                let expected = &raw[start..start + frame_bytes];
                match &picture.data {
                    PixelData::Yuv16 { bits: 10, chroma: Chroma::C422, planes, .. } if suffix == "yuv" => {
                        let samples = planes.iter().flat_map(|p| p.iter().copied());
                        assert!(samples.eq(expected.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes)), "{base} frame {i}");
                    }
                    PixelData::Rgba8(rgba) if suffix == "rgb" => {
                        let samples = rgba.as_chunks::<4>().0.iter().flat_map(|p| p[..3].iter().copied());
                        assert!(samples.eq(expected.iter().copied()), "{base} frame {i}");
                    }
                    _ => panic!("{base}: unexpected picture layout"),
                }
            }
        }
    }
}
