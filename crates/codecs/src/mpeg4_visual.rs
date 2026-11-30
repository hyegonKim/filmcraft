//! MPEG-4 Visual (ISO/IEC 14496-2:2004) using the OxideAV packet decoder.

use std::sync::Arc;

use filmcraft_frame::{Chroma, PixelData, VideoFrame};
use filmcraft_isobmff::{CodecConfig, SampleEntry};
use filmcraft_time::Tick;
use oxideav_core::{CodecId, CodecParameters, DecoderLimits, Frame, Packet, PixelFormat, TimeBase, VideoPlane};

use crate::{CodecError, DecodedFrame, Result, VideoDecoder};

const MAX_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_CONFIGURATION_BYTES: usize = 1024 * 1024;
const MAX_PACKET_BYTES: usize = 64 * 1024 * 1024;

fn error(message: impl std::fmt::Display) -> CodecError {
    CodecError::Decode(format!("MPEG-4 Visual: {message}"))
}

fn descriptor(raw: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, mut remaining) = raw.split_first()?;
    let mut size = 0;
    for _ in 0..4 {
        let (&byte, next) = remaining.split_first()?;
        remaining = next;
        size = (size << 7) | usize::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            let (payload, rest) = remaining.split_at_checked(size)?;
            return Some((tag, payload, rest));
        }
    }
    None
}

/// ISO/IEC 14496-1 ES_Descriptor / DecoderConfigDescriptor in a VisualSampleEntry.
pub(crate) fn esds_config(raw: &[u8]) -> Option<(u8, &[u8])> {
    let box_ = filmcraft_isobmff::boxes::boxes(raw.get(78..)?).map_while(std::result::Result::ok).find(|b| b.kind.0 == *b"esds")?;
    let (tag, es, _) = descriptor(box_.payload.get(4..)?)?;
    if tag != 3 {
        return None;
    }
    let flags = *es.get(2)?;
    let url_at = 3 + usize::from(flags & 0x80 != 0) * 2;
    let url_len = if flags & 0x40 != 0 { 1 + usize::from(*es.get(url_at)?) } else { 0 };
    let config_at = url_at + url_len + usize::from(flags & 0x20 != 0) * 2;
    let (tag, config, _) = descriptor(es.get(config_at..)?)?;
    if tag != 4 {
        return None;
    }
    let object_type = *config.first()?;
    let extra = config.get(13..).and_then(descriptor).filter(|(tag, _, _)| *tag == 5).map_or(&[][..], |(_, payload, _)| payload);
    Some((object_type, extra))
}

pub(crate) fn factory(entry: &SampleEntry) -> Option<Result<Box<dyn VideoDecoder>>> {
    let CodecConfig::Unknown { fourcc, raw } = &entry.codec else { return None };
    if fourcc.0 != *b"mp4v" {
        return None;
    }
    let extra = match esds_config(raw) {
        Some((0x20, extra)) => extra,
        Some(_) => return None, // mp4v also carries other MPEG video object types.
        None if raw.starts_with(b"\x00\x00\x01") => raw,
        None => &[],
    };
    let size = entry.video.as_ref().map(|v| (u32::from(v.width), u32::from(v.height)));
    Some(decoder(size, extra))
}

pub(crate) fn decoder(size: Option<(u32, u32)>, extra: &[u8]) -> Result<Box<dyn VideoDecoder>> {
    if extra.len() > MAX_CONFIGURATION_BYTES || size.is_some_and(|(w, h)| u64::from(w) * u64::from(h) > MAX_PIXELS) {
        return Err(error("configuration exceeds the decoder limits"));
    }
    let mut params = CodecParameters::video(CodecId::new("mpeg4video")).with_limits(DecoderLimits::default().with_max_pixels_per_frame(MAX_PIXELS));
    if let Some((w, h)) = size {
        params.width = Some(w);
        params.height = Some(h);
    }
    params.extradata.extend_from_slice(extra);
    params.options = params.options.set("ecosystem-compat", "true");
    Ok(Box::new(Mpeg4Visual { inner: oxideav_mpeg4video::make_decoder(&params).map_err(error)?, size, first_reference: None }))
}

struct Mpeg4Visual {
    inner: Box<dyn oxideav_core::Decoder>,
    size: Option<(u32, u32)>,
    first_reference: Option<i64>,
}

fn picture_plane(plane: VideoPlane, width: usize, height: usize) -> Result<Arc<Vec<u8>>> {
    let min_len = plane.stride.checked_mul(height.saturating_sub(1)).and_then(|n| n.checked_add(width));
    if plane.stride < width || min_len.is_none_or(|n| n > plane.data.len()) {
        return Err(error("incomplete decoded plane"));
    }
    Ok(Arc::new(crate::video::tight_plane(plane.data, plane.stride, width, height)))
}

impl Mpeg4Visual {
    fn drain(&mut self) -> Result<Vec<DecodedFrame>> {
        let mut frames = Vec::new();
        loop {
            let picture = match self.inner.receive_frame() {
                Ok(Frame::Video(frame)) => frame,
                Ok(Frame::StreamParams(params)) => {
                    self.size = params.width.zip(params.height).or(self.size);
                    continue;
                }
                Err(oxideav_core::Error::NeedMore | oxideav_core::Error::Eof) => return Ok(frames),
                Err(e) => return Err(error(e)),
                _ => return Err(error("unexpected decoded media type")),
            };
            let params = self.inner.output_params().ok_or_else(|| error("missing picture format"))?;
            let (w, h) = params.width.zip(params.height).or(self.size).ok_or_else(|| error("missing picture dimensions"))?;
            if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_PIXELS || params.pixel_format != Some(PixelFormat::Yuv420P) {
                return Err(CodecError::Unsupported("MPEG-4 Visual playback requires bounded 8-bit 4:2:0 pictures".into()));
            }
            let [y, cb, cr] = <[_; 3]>::try_from(picture.planes).map_err(|_| error("invalid picture plane count"))?;
            let (cw, ch) = (w.div_ceil(2) as usize, h.div_ceil(2) as usize);
            let planes = [picture_plane(y, w as usize, h as usize)?, picture_plane(cb, cw, ch)?, picture_plane(cr, cw, ch)?];
            let frame = VideoFrame {
                width: w,
                height: h,
                color: filmcraft_color::ColorInfo { matrix: filmcraft_frame::default_matrix(w, h), ..filmcraft_color::ColorInfo::REC709 },
                data: PixelData::Yuv8 { planes, chroma: Chroma::C420, alpha: None },
                par: (1, 1),
                pts: Tick::ZERO,
            };
            let pts = picture.pts.ok_or_else(|| error("missing presentation timestamp"))?;
            frames.push(DecodedFrame { pts, frame, draft: false });
        }
    }
}

impl VideoDecoder for Mpeg4Visual {
    fn decode(&mut self, sample: &[u8], pts: i64) -> Result<Vec<DecodedFrame>> {
        if sample.len() > MAX_PACKET_BYTES {
            return Err(error("packet exceeds its size limit"));
        }
        // A seek into an open GOP starts at its I-VOP. The following B-VOPs that are
        // presented before it require an earlier reference, which this seek skipped.
        match vop_type(sample) {
            Some(0) => {
                self.first_reference.get_or_insert(pts);
            }
            Some(2) if self.first_reference.is_some_and(|first| pts < first) => return Ok(Vec::new()),
            _ => {}
        }
        let packet = Packet::new(0, TimeBase::new(1, 1), sample.to_vec()).with_pts(pts);
        self.inner.send_packet(&packet).map_err(error)?;
        self.drain()
    }

    fn flush(&mut self) -> Vec<DecodedFrame> {
        if self.inner.flush().is_err() {
            return Vec::new();
        }
        self.drain().unwrap_or_default()
    }

    fn reset(&mut self) {
        let _ = self.inner.reset();
        self.first_reference = None;
    }

    fn name(&self) -> &str {
        "MPEG-4 Visual"
    }

    fn is_random_access(&self, sample: &[u8]) -> Option<bool> {
        vop_type(sample).map(|kind| kind == 0)
    }

    fn is_disposable(&self, sample: &[u8]) -> bool {
        vop_type(sample) == Some(2)
    }
}

pub(crate) fn vop_type(sample: &[u8]) -> Option<u8> {
    sample.windows(5).find(|w| w[..4] == *b"\x00\x00\x01\xb6").map(|w| w[4] >> 6)
}
