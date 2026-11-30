//! Frame-wrapped JPEG XS (ISO/IEC 21122-1:2022, SMPTE ST 2124:2020).

use std::borrow::Cow;
use std::sync::Arc;

use filmcraft_color::ColorInfo;
use filmcraft_frame::{Chroma, PixelData, VideoFrame};
use filmcraft_time::Tick;
use oxideav_jpegxs::{DecodeOptions, Plane};

use crate::{CodecError, DecodedFrame, Result, VideoDecoder};

pub(crate) const FRAME_WRAPPED: [u8; 16] = *b"\x06\x0e\x2b\x34\x04\x01\x01\x0d\x0d\x01\x03\x01\x02\x21\x01\x00";

pub(crate) fn is_frame_wrapped(track: &craft_media::mxf::EssenceTrack) -> bool {
    track.essence_container.is_some_and(|ul| ul.0 == FRAME_WRAPPED)
}

pub(crate) struct JpegXsDecoder {
    pub width: u32,
    pub height: u32,
    pub color: ColorInfo,
}

fn error(message: impl std::fmt::Display) -> CodecError {
    CodecError::Decode(format!("JPEG XS: {message}"))
}

fn plane(plane: Plane, w: usize, h: usize) -> Result<Vec<u8>> {
    if plane.stride < w || plane.stride.checked_mul(h.saturating_sub(1)).and_then(|n| n.checked_add(w)).is_none_or(|n| n > plane.data.len()) {
        return Err(error("incomplete image component"));
    }
    Ok(crate::video::tight_plane(plane.data, plane.stride, w, h))
}

fn decoder_input(sample: &[u8]) -> Cow<'_, [u8]> {
    // Plev is a resource class. The reader checks the coded dimensions and allocation
    // limits below. Omit the level hint in the decoder's copy because the backend's
    // level table rejects the level codes used by SVT-JPEG-XS.
    let [0xff, 0x10, 0xff, 0x50, hi, lo, ..] = sample else { return Cow::Borrowed(sample) };
    let cap_len = usize::from(u16::from_be_bytes([*hi, *lo]));
    let pih = cap_len + 4;
    if cap_len < 2 || sample.get(pih..pih + 4) != Some(&[0xff, 0x12, 0, 26][..]) {
        return Cow::Borrowed(sample);
    }
    match sample.get(pih + 10..pih + 12) {
        None | Some([0, 0]) => Cow::Borrowed(sample),
        Some(_) => {
            let mut data = sample.to_vec();
            data[pih + 10..pih + 12].fill(0);
            Cow::Owned(data)
        }
    }
}

impl VideoDecoder for JpegXsDecoder {
    fn decode(&mut self, sample: &[u8], pts: i64) -> Result<Vec<DecodedFrame>> {
        let pixels = u64::from(self.width) * u64::from(self.height);
        if pixels == 0 || pixels > 40_000_000 || sample.len() > 128 * 1024 * 1024 {
            return Err(error("picture exceeds the decoder limits"));
        }
        let mut opts = DecodeOptions::default();
        opts.max_width = Some(self.width);
        opts.max_height = Some(self.height);
        opts.max_pixels = Some(pixels);
        opts.max_bytes = Some(512 * 1024 * 1024);
        let picture = oxideav_jpegxs::decode_components_with(&decoder_input(sample), &opts).map_err(error)?;
        if (picture.width, picture.height) != (self.width, self.height) || picture.cpih != 0 || picture.sampling != [(1, 1), (2, 1), (2, 1)] {
            return Err(CodecError::Unsupported("JPEG XS MXF playback requires progressive YCbCr 4:2:2 codestreams".into()));
        }
        let [bits, cb_bits, cr_bits] = picture.bit_depths.as_slice() else { return Err(error("expected 3 image components")) };
        if bits != cb_bits || bits != cr_bits || !matches!(bits, 8 | 10 | 12) {
            return Err(CodecError::Unsupported("JPEG XS MXF playback requires uniform 8-, 10- or 12-bit samples".into()));
        }
        let [y, cb, cr] = <[_; 3]>::try_from(picture.planes).map_err(|_| error("expected 3 image planes"))?;
        let bytes = if *bits == 8 { 1 } else { 2 };
        let h = self.height as usize;
        let w = self.width as usize;
        let cw = w.div_ceil(2);
        let planes = [plane(y, w * bytes, h)?, plane(cb, cw * bytes, h)?, plane(cr, cw * bytes, h)?];
        let data = if bytes == 1 {
            PixelData::Yuv8 { planes: planes.map(Arc::new), chroma: Chroma::C422, alpha: None }
        } else {
            PixelData::Yuv16 {
                planes: planes.map(|p| Arc::new(p.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect())),
                bits: u32::from(*bits),
                chroma: Chroma::C422,
                alpha: None,
            }
        };
        let frame = VideoFrame { width: self.width, height: self.height, color: self.color, data, par: (1, 1), pts: Tick::ZERO };
        Ok(vec![DecodedFrame { pts, frame, draft: false }])
    }

    fn flush(&mut self) -> Vec<DecodedFrame> {
        Vec::new()
    }
    fn reset(&mut self) {}
    fn name(&self) -> &str {
        "JPEG XS"
    }
    fn intra_only(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use filmcraft_media::FrameRequest;
    use filmcraft_time::FrameRate;

    #[test]
    fn independently_wrapped_main_422_10_seeks_and_decodes() {
        let Ok(path) = std::env::var("FILMCRAFT_JPEG_XS_MXF_FIXTURE") else { return };
        let reference = std::env::var_os("FILMCRAFT_JPEG_XS_YUV_FIXTURE").expect("set the SVT-decoded YUV fixture");
        let raw = std::fs::read(reference).unwrap();
        let source = crate::open_bytes(&path, std::fs::read(&path).unwrap().into()).unwrap();
        let video = source.info().video.as_ref().unwrap();
        assert_eq!((video.width, video.height, video.codec.as_str()), (128, 96, "JPEG XS"));
        let pixels = 128 * 96;
        assert_eq!(raw.len(), 3 * pixels * 4);
        for index in [2, 0, 1] {
            let frame = source.video_frame(FrameRequest::full(FrameRate::FPS_25.tick_of(index))).unwrap();
            let filmcraft_frame::PixelData::Yuv16 { chroma: filmcraft_frame::Chroma::C422, bits: 10, planes, .. } = &frame.data else {
                panic!("expected 10-bit 4:2:2");
            };
            let at = index as usize * pixels * 4;
            let expected = raw[at..at + pixels * 4].as_chunks::<2>().0;
            let mut compare = planes.iter().flat_map(|plane| plane.iter()).zip(expected);
            assert!(compare.all(|(&actual, &bytes)| actual.abs_diff(u16::from_le_bytes(bytes)) <= 1), "frame {index} disagrees with SVT");
        }
    }
}
