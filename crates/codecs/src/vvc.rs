//! VVC access units in ISO BMFF and Matroska.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;

use filmcraft_bitstream::length_prefixed_nals;
use filmcraft_frame::{Chroma, PixelData, VideoFrame};
use filmcraft_isobmff::boxes::{Reader, boxes};
use filmcraft_isobmff::{CodecConfig, SampleEntry};
use filmcraft_time::Tick;
use nanocodec::common::colour::ColourInfo;
use nanocodec::common::{DecodedPicture, PlaneIndex, Sample, ShownPicture};
use nanocodec::vvc::Decoder;

use crate::codec_worker::CodecWorker;
use crate::stream_color::{ColorCodes, resolve};
use crate::{CodecError, DecodedFrame, Result, VideoDecoder};

pub(crate) const MATROSKA_CODEC_ID: &str = "V_MPEGI/ISO/VVC";
const MAX_CONFIGURATION_BYTES: usize = 1 << 20;
const MAX_CONFIGURATION_NALS: usize = 256;
const MAX_PENDING_PICTURES: usize = 64;
const MAX_LUMA_SAMPLES: usize = 1 << 26;

fn config_error(error: impl std::fmt::Display) -> CodecError {
    CodecError::Container(format!("VVC configuration: {error}"))
}

fn decode_error(error: impl std::fmt::Display) -> CodecError {
    CodecError::Decode(format!("VVC: {error}"))
}

struct DecoderConfig {
    length_size: usize,
    nals: Vec<Vec<u8>>,
}

impl DecoderConfig {
    fn from_entry(raw: &[u8]) -> Result<Self> {
        // Matroska supplies the record directly. ISO BMFF supplies a VisualSampleEntry
        // followed by its child boxes, including the vvcC FullBox.
        if raw.first().is_some_and(|tag| tag & 0xf8 == 0xf8) {
            return Self::parse(raw);
        }
        let children = raw.get(78..).ok_or_else(|| config_error("missing visual sample entry"))?;
        for b in boxes(children) {
            let b = b.map_err(config_error)?;
            if b.kind.0 == *b"vvcC" {
                let data = b.payload.strip_prefix(&[0; 4]).ok_or_else(|| config_error("unsupported vvcC version or flags"))?;
                return Self::parse(data);
            }
        }
        Err(config_error("missing vvcC box"))
    }

    fn parse(data: &[u8]) -> Result<Self> {
        if data.len() > MAX_CONFIGURATION_BYTES {
            return Err(config_error("record exceeds its size limit"));
        }
        let mut r = Reader::labeled(data, "VVCDecoderConfigurationRecord");
        let flags = r.u8().map_err(config_error)?;
        let length_size = usize::from((flags >> 1) & 3) + 1;
        if flags & 0xf8 != 0xf8 || length_size == 3 {
            return Err(config_error("invalid NAL length field"));
        }
        if flags & 1 != 0 {
            let num_sublayers = ((r.u16().map_err(config_error)? >> 4) & 7) as u8;
            r.skip(1).map_err(config_error)?; // bit depth and reserved bits
            let constraints = usize::from(r.u8().map_err(config_error)? & 0x3f);
            if constraints == 0 || num_sublayers == 0 {
                return Err(config_error("invalid profile-tier-level record"));
            }
            r.skip(2 + constraints).map_err(config_error)?; // profile, tier, level and constraints
            if num_sublayers > 1 {
                let present = r.u8().map_err(config_error)? >> (9 - num_sublayers);
                r.skip(present.count_ones() as usize).map_err(config_error)?;
            }
            let subprofiles = usize::from(r.u8().map_err(config_error)?);
            r.skip(subprofiles * 4 + 6).map_err(config_error)?; // subprofiles, dimensions and frame rate
        }
        let arrays = r.u8().map_err(config_error)?;
        let mut nals = Vec::new();
        for _ in 0..arrays {
            let kind = r.u8().map_err(config_error)? & 0x1f;
            // An OPI or DCI array contains one NAL and omits the count.
            let count = if matches!(kind, 12 | 13) { 1 } else { usize::from(r.u16().map_err(config_error)?) };
            if nals.len() + count > MAX_CONFIGURATION_NALS {
                return Err(config_error("too many initial NAL units"));
            }
            for _ in 0..count {
                let len = usize::from(r.u16().map_err(config_error)?);
                let nal = r.bytes(len).map_err(config_error)?;
                if nal_type(nal) != Some(kind) {
                    return Err(config_error("invalid NAL header in configuration array"));
                }
                nals.push(nal.to_vec());
            }
        }
        Ok(Self { length_size, nals })
    }
}

fn nal_type(nal: &[u8]) -> Option<u8> {
    match nal {
        [a, b, ..] if a & 0xc0 == 0 && b & 7 != 0 => Some(b >> 3),
        _ => None,
    }
}

fn copy_picture<T: Sample>(picture: ShownPicture<'_, T>) -> Result<[Arc<Vec<T>>; 3]> {
    let (w, h) = (picture.width(), picture.height());
    if w == 0 || h == 0 || w.checked_mul(h).is_none_or(|n| n > MAX_LUMA_SAMPLES) {
        return Err(decode_error("picture exceeds its size limit"));
    }
    let copy = |index: PlaneIndex, w: usize, h: usize| -> Result<Arc<Vec<T>>> {
        let plane = picture.plane(index);
        if (w, h) != (plane.width(), plane.height()) {
            return Err(CodecError::Unsupported("VVC picture is outside the supported 4:2:0 layout".into()));
        }
        let mut samples = Vec::new();
        samples.try_reserve_exact(w * h).map_err(decode_error)?;
        for y in 0..h {
            samples.extend_from_slice(plane.row(y));
        }
        Ok(Arc::new(samples))
    };
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    Ok([copy(PlaneIndex::Y, w, h)?, copy(PlaneIndex::U, cw, ch)?, copy(PlaneIndex::V, cw, ch)?])
}

fn frame(width: usize, height: usize, color: ColourInfo, data: PixelData) -> VideoFrame {
    let (width, height) = (width as u32, height as u32);
    let (primaries, transfer, matrix) = color.description.map_or((2, 2, 2), |c| (c.primaries, c.transfer, c.matrix));
    let color = resolve(width, height, &[ColorCodes { primaries, transfer, matrix, full_range: Some(color.full_range) }]);
    VideoFrame { width, height, color, data, par: (1, 1), pts: Tick::ZERO }
}

fn eight_bit(picture: ShownPicture<'_>, color: ColourInfo) -> Result<VideoFrame> {
    let (w, h) = (picture.width(), picture.height());
    let planes = copy_picture(picture)?;
    Ok(frame(w, h, color, PixelData::Yuv8 { planes, chroma: Chroma::C420, alpha: None }))
}

fn high_bit(picture: ShownPicture<'_, u16>, bits: u32, color: ColourInfo) -> Result<VideoFrame> {
    let (w, h) = (picture.width(), picture.height());
    let planes = copy_picture(picture)?;
    Ok(frame(w, h, color, PixelData::Yuv16 { planes, bits, chroma: Chroma::C420, alpha: None }))
}

struct DecoderState {
    decoder: Option<Decoder>,
    config: DecoderConfig,
    pending: BinaryHeap<Reverse<i64>>,
}

impl DecoderState {
    fn prime(&mut self) -> Result<()> {
        let mut decoder = Decoder::new();
        for nal in &self.config.nals {
            decoder.push_nal_shown(nal).map_err(decode_error)?;
        }
        self.decoder = Some(decoder);
        Ok(())
    }

    fn attach_time(pending: &mut BinaryHeap<Reverse<i64>>, frame: VideoFrame) -> Result<DecodedFrame> {
        let Reverse(pts) = pending.pop().ok_or_else(|| decode_error("decoded picture has no presentation timestamp"))?;
        Ok(DecodedFrame { pts, frame, draft: false })
    }

    fn collect(decoder: &mut Decoder, pending: &mut BinaryHeap<Reverse<i64>>, output: &mut Vec<DecodedFrame>) -> Result<()> {
        while let Some(out) = decoder.next_output() {
            let color = decoder.colour();
            let frame = match out {
                DecodedPicture::Eight(picture) => eight_bit(picture.view(), color)?,
                DecodedPicture::High(picture) => high_bit(picture.view(), picture.depths.luma.bits(), color)?,
            };
            output.push(Self::attach_time(pending, frame)?);
        }
        Ok(())
    }

    fn decode(&mut self, data: &[u8], pts: i64) -> Result<Vec<DecodedFrame>> {
        if self.decoder.is_none() {
            self.prime()?;
        }
        let decoder = self.decoder.as_mut().ok_or_else(|| decode_error("decoder did not start"))?;
        let nals = length_prefixed_nals(data, self.config.length_size).map_err(decode_error)?;
        let mut has_picture = false;
        let mut output = Vec::new();
        for nal in nals {
            let kind = nal_type(nal).ok_or_else(|| decode_error("invalid NAL header"))?;
            if kind <= 11 && !has_picture {
                if self.pending.len() >= MAX_PENDING_PICTURES {
                    return Err(decode_error("too many pictures awaiting output"));
                }
                self.pending.push(Reverse(pts));
                has_picture = true;
            }
            if decoder.push_nal_shown(nal).map_err(decode_error)? {
                let color = decoder.colour();
                let frame = if let Some((picture, depths)) = decoder.shown_high() {
                    high_bit(picture, depths.luma.bits(), color)?
                } else {
                    eight_bit(decoder.shown().ok_or_else(|| decode_error("missing decoded picture"))?, color)?
                };
                output.push(Self::attach_time(&mut self.pending, frame)?);
            }
            Self::collect(decoder, &mut self.pending, &mut output)?;
        }
        Ok(output)
    }

    fn flush(&mut self) -> Result<Vec<DecodedFrame>> {
        let mut output = Vec::new();
        if let Some(decoder) = self.decoder.as_mut() {
            decoder.flush().map_err(decode_error)?;
            Self::collect(decoder, &mut self.pending, &mut output)?;
        }
        Ok(output)
    }
}

struct VvcDecoder {
    worker: CodecWorker<DecoderState>,
}

impl VideoDecoder for VvcDecoder {
    fn decode(&mut self, data: &[u8], pts: i64) -> Result<Vec<DecodedFrame>> {
        let data = data.to_vec();
        self.worker.call(move |state| state.decode(&data, pts)).map_err(decode_error)?
    }

    fn flush(&mut self) -> Vec<DecodedFrame> {
        self.worker.call(DecoderState::flush).map_err(decode_error).and_then(|r| r).unwrap_or_else(|e| {
            log::warn!("{e}");
            Vec::new()
        })
    }

    fn reset(&mut self) {
        let _ = self.worker.call(|state| {
            state.decoder = None;
            state.pending.clear();
        });
    }

    fn name(&self) -> &str {
        "VVC (software)"
    }
}

pub(crate) fn factory(entry: &SampleEntry) -> Option<Result<Box<dyn VideoDecoder>>> {
    let CodecConfig::Unknown { fourcc, raw } = &entry.codec else { return None };
    if !matches!(&fourcc.0, b"vvc1" | b"vvi1") {
        return None;
    }
    Some(DecoderConfig::from_entry(raw).and_then(|config| {
        let worker =
            CodecWorker::start("filmcraft-vvc-decode", move || Ok(DecoderState { decoder: None, config, pending: BinaryHeap::new() })).map_err(decode_error)?;
        Ok(Box::new(VvcDecoder { worker }) as Box<dyn VideoDecoder>)
    }))
}
