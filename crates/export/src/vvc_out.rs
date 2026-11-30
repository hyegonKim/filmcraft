//! VVC Main 10 profile software export with 8-bit samples and an MP4 vvc1 sample entry.

use filmcraft_bitstream::{BitReader, annexb_nals, unescape_rbsp};
use filmcraft_codecs::codec_worker::CodecWorker;
use filmcraft_isobmff::{CodecConfig, FourCc, SampleEntry};
use filmcraft_time::FrameRate;
use nanocodec::common::PlaneView;
use nanocodec::common::colour::{ColourDescription, ColourInfo};
use nanocodec::vvc::VvcBackend;
use nanocodec::{Codec, Encoder, EncoderConfig, ParamOverrides, RawFrame, StreamSignal};

use crate::convert::covers;
use crate::{EncodedPacket, EncoderFrame, ExportError, ExportSettings, Format, Result, Stage, VideoEncoder, rgba_to_yuv420_8, timed};

const VVC1: FourCc = FourCc(*b"vvc1");
const REC709: ColourDescription = ColourDescription { primaries: 1, transfer: 1, matrix: 1 };

fn encode_error(error: impl std::fmt::Display) -> ExportError {
    ExportError::Encode(format!("VVC: {error}"))
}

/// PTL and coded size from the encoder's single-layer SPS.
fn write_configuration(sps: &[u8]) -> Result<Vec<u8>> {
    let rbsp = unescape_rbsp(sps.get(2..).ok_or_else(|| encode_error("missing SPS payload"))?);
    let mut r = BitReader::new(&rbsp);
    r.skip(8).map_err(encode_error)?; // SPS and VPS identifiers
    let sublayers = r.read_bits(3).map_err(encode_error)? + 1;
    let chroma = r.read_bits(2).map_err(encode_error)?;
    r.skip(2).map_err(encode_error)?; // CTU size
    if !r.read_flag().map_err(encode_error)? || sublayers != 1 || chroma != 1 {
        return Err(encode_error("unexpected SPS profile or chroma layout"));
    }
    let profile_and_tier = r.read_bits(8).map_err(encode_error)? as u8;
    let level = r.read_bits(8).map_err(encode_error)? as u8;
    let frame_and_multilayer = r.read_bits(2).map_err(encode_error)? as u8;
    if r.read_bits(6).map_err(encode_error)? != 0 || r.read_bits(8).map_err(encode_error)? != 0 {
        return Err(encode_error("unexpected SPS constraints or subprofiles"));
    }
    r.skip(1).map_err(encode_error)?; // GDR enabled
    if r.read_flag().map_err(encode_error)? {
        r.skip(1).map_err(encode_error)?; // resolution may change within a CVS
    }
    let width = u16::try_from(r.read_ue().map_err(encode_error)?).map_err(encode_error)?;
    let height = u16::try_from(r.read_ue().map_err(encode_error)?).map_err(encode_error)?;

    // ISO/IEC 14496-15:2024. Four-byte NAL lengths, PTL present.
    let mut record = vec![0xff, 0, (sublayers as u8) << 4 | chroma as u8, 0x1f];
    record.extend_from_slice(&[1, profile_and_tier, level, frame_and_multilayer << 6, 0]);
    record.extend_from_slice(&width.to_be_bytes());
    record.extend_from_slice(&height.to_be_bytes());
    record.extend_from_slice(&[0, 0]); // average frame rate is unspecified here; stts is exact
    Ok(record)
}

fn sample_entry(width: u16, height: u16, parameter_sets: &[Vec<Vec<u8>>; 3]) -> Result<SampleEntry> {
    let sps = parameter_sets[1].first().ok_or_else(|| encode_error("encoder omitted the SPS"))?;
    if parameter_sets[2].is_empty() {
        return Err(encode_error("encoder omitted the PPS"));
    }
    let mut record = write_configuration(sps)?;
    record.push(parameter_sets.iter().filter(|set| !set.is_empty()).count() as u8);
    for (kind, set) in (14u8..=16).zip(parameter_sets).filter(|(_, set)| !set.is_empty()) {
        record.push(0x80 | kind);
        record.extend_from_slice(&u16::try_from(set.len()).map_err(encode_error)?.to_be_bytes());
        for nal in set {
            record.extend_from_slice(&u16::try_from(nal.len()).map_err(encode_error)?.to_be_bytes());
            record.extend_from_slice(nal);
        }
    }

    // ISO BMFF VisualSampleEntry. The container crate retains unmodelled entries as raw payloads.
    let mut raw = vec![0; 78];
    raw[6..8].copy_from_slice(&1u16.to_be_bytes());
    raw[24..26].copy_from_slice(&width.to_be_bytes());
    raw[26..28].copy_from_slice(&height.to_be_bytes());
    raw[28..32].copy_from_slice(&0x0048_0000u32.to_be_bytes());
    raw[32..36].copy_from_slice(&0x0048_0000u32.to_be_bytes());
    raw[40..42].copy_from_slice(&1u16.to_be_bytes());
    raw[42..46].copy_from_slice(b"\x03VVC");
    raw[74..76].copy_from_slice(&24u16.to_be_bytes());
    raw[76..78].copy_from_slice(&u16::MAX.to_be_bytes());
    raw.extend_from_slice(&u32::try_from(12 + record.len()).map_err(encode_error)?.to_be_bytes());
    raw.extend_from_slice(b"vvcC");
    raw.extend_from_slice(&[0; 4]); // FullBox version and flags
    raw.extend_from_slice(&record);
    raw.extend_from_slice(b"\x00\x00\x00\x13colrnclx");
    for code in [REC709.primaries, REC709.transfer, REC709.matrix] {
        raw.extend_from_slice(&u16::from(code).to_be_bytes());
    }
    raw.push(0); // limited range

    Ok(SampleEntry::video(VVC1, CodecConfig::Unknown { fourcc: VVC1, raw }, width, height))
}

struct VvcEncoder {
    worker: CodecWorker<Encoder<VvcBackend>>,
    size: (u16, u16),
    entry: SampleEntry,
    parameter_sets: [Vec<Vec<u8>>; 3],
    timescale: u32,
    duration: u32,
    planes: [Vec<u8>; 3],
}

impl VvcEncoder {
    fn new(width: u32, height: u32, rate: FrameRate, settings: &ExportSettings) -> Result<Self> {
        let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height)) else {
            return Err(ExportError::Unsupported("VVC dimensions must fit an MP4 sample entry".into()));
        };
        let (Ok(timescale), Ok(duration)) = (u32::try_from(rate.num), u32::try_from(rate.den)) else {
            return Err(ExportError::Unsupported("invalid VVC frame rate".into()));
        };
        if timescale == 0 || duration == 0 {
            return Err(ExportError::Unsupported("invalid VVC frame rate".into()));
        }
        let config = EncoderConfig {
            codec: Codec::Vvc,
            width: usize::from(width),
            height: usize::from(height),
            frame_rate: nanocodec::FrameRate { num: timescale, den: duration },
            quantizer: ((100 - u32::from(settings.quality.clamp(1, 100))) * 63 + 49) / 99,
            intra_period: settings.keyframe_distance.unwrap_or(48).max(1),
            block_log2: 4,
            key_qp_offset: None,
            temporal_layers: 1,
            signal: StreamSignal { colour: ColourInfo { description: Some(REC709), full_range: false }, ..Default::default() },
            params: ParamOverrides::default().coding_every_frame(),
        };
        let worker = CodecWorker::start("filmcraft-vvc-encode", move || Encoder::new(config).map_err(|e| e.to_string())).map_err(encode_error)?;
        let entry = SampleEntry::video(VVC1, CodecConfig::Unknown { fourcc: VVC1, raw: Vec::new() }, width, height);
        Ok(Self { worker, size: (width, height), entry, parameter_sets: Default::default(), timescale, duration, planes: Default::default() })
    }

    fn packet(&mut self, data: &[u8]) -> Result<EncodedPacket> {
        let pending_configuration = self.parameter_sets[1].is_empty();
        let mut sample = Vec::new();
        let mut key = false;
        let mut has_picture = false;
        for nal in annexb_nals(data) {
            let kind = nal.get(1).ok_or_else(|| encode_error("short NAL header"))? >> 3;
            match kind {
                14..=16 => {
                    let set = &mut self.parameter_sets[usize::from(kind - 14)];
                    if pending_configuration {
                        set.push(nal.to_vec());
                    } else if !set.iter().any(|n| n == nal) {
                        return Err(encode_error("parameter set changed during a constant-format export"));
                    }
                }
                _ => {
                    key |= (7..=9).contains(&kind);
                    has_picture |= kind <= 11;
                    sample.extend_from_slice(&u32::try_from(nal.len()).map_err(encode_error)?.to_be_bytes());
                    sample.extend_from_slice(nal);
                }
            }
        }
        if !has_picture {
            return Err(encode_error("encoder omitted the picture"));
        }
        if pending_configuration {
            self.entry = sample_entry(self.size.0, self.size.1, &self.parameter_sets)?;
        }
        Ok(EncodedPacket { data: sample, key, duration: self.duration, composition_offset: 0 })
    }
}

impl VideoEncoder for VvcEncoder {
    fn sample_entry(&self) -> SampleEntry {
        self.entry.clone()
    }

    fn timescale(&self) -> u32 {
        self.timescale
    }

    fn encode(&mut self, f: &EncoderFrame) -> Result<Vec<EncodedPacket>> {
        let (w, h) = (usize::from(self.size.0), usize::from(self.size.1));
        if (f.width, f.height) != (u32::from(self.size.0), u32::from(self.size.1)) || f.hdr.is_some() || !covers(f.rgba.len(), w, h, 4) {
            return Err(encode_error("a complete SDR frame matching the output dimensions is required"));
        }
        let [y, u, v] = &mut self.planes;
        timed(Stage::Convert, || rgba_to_yuv420_8(f.rgba, w, h, y, u, v));
        let planes = std::mem::take(&mut self.planes);
        let (planes, encoded) = self
            .worker
            .call(move |encoder| {
                let encoded = (|| {
                    let view = |i: usize, w, h| PlaneView::new(&planes[i], w, w, h).ok_or_else(|| encode_error("invalid input plane"));
                    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
                    let input = RawFrame::i420(view(0, w, h)?, view(1, cw, ch)?, view(2, cw, ch)?);
                    encoder.encode_raw(&input).map(|p| p.data).map_err(encode_error)
                })();
                (planes, encoded)
            })
            .map_err(encode_error)?;
        self.planes = planes;
        Ok(vec![self.packet(&encoded?)?])
    }

    fn flush(&mut self) -> Result<Vec<EncodedPacket>> {
        // One coded picture has already been returned for each complete input frame.
        Ok(Vec::new())
    }
}

pub(crate) fn factory(format: Format, width: u32, height: u32, rate: FrameRate, settings: &ExportSettings) -> Option<Result<Box<dyn VideoEncoder>>> {
    (format == Format::Vvc).then(|| VvcEncoder::new(width, height, rate, settings).map(|e| Box::new(e) as Box<dyn VideoEncoder>))
}
