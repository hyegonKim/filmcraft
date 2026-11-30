//! MPEG-5 EVC sample entries and GOP decoding with XEVD.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};

use filmcraft_bitstream::{BitReader, length_prefixed_nals, unescape_rbsp};
use filmcraft_color::ColorInfo;
use filmcraft_frame::{Chroma, PixelData, Region, VideoFrame};
use filmcraft_isobmff::boxes::{Reader, boxes};
use filmcraft_isobmff::{CodecConfig, FourCc, SampleEntry, Track};
use filmcraft_time::Tick;

use crate::{CodecError, Result, codec_tool};

pub const ENCODER_ENV: &str = "FILMCRAFT_XEVE";
const DECODER_ENV: &str = "FILMCRAFT_XEVD";
const MAX_PACKET: usize = 64 << 20;
const MAX_CONFIGURATION: usize = 1 << 20;
const MAX_PIXELS: u64 = 1 << 26;
const EVC1: FourCc = FourCc(*b"evc1");

fn invalid(e: impl std::fmt::Display) -> CodecError {
    CodecError::Container(format!("EVC: {e}"))
}

pub fn nal_type(nal: &[u8]) -> Option<u8> {
    match nal {
        [a, b, ..] if a & 128 == 0 && b & 63 == 0 => ((a >> 1) & 63).checked_sub(1),
        _ => None,
    }
}

struct Sps {
    profile: u8,
    level: u8,
    tools: [u32; 2],
    chroma: u8,
    width: u16,
    height: u16,
    luma_depth: u8,
    chroma_depth: u8,
}

impl Sps {
    fn parse(nal: &[u8]) -> Result<Self> {
        if nal_type(nal) != Some(24) || nal.len() > MAX_CONFIGURATION {
            return Err(invalid("invalid sequence parameter set"));
        }
        let data = unescape_rbsp(&nal[2..]);
        let mut r = BitReader::new(&data);
        r.read_ue().map_err(invalid)?;
        let profile = r.read_bits(8).map_err(invalid)? as u8;
        let level = r.read_bits(8).map_err(invalid)? as u8;
        let tools = [r.read_bits(32).map_err(invalid)? as u32, r.read_bits(32).map_err(invalid)? as u32];
        let chroma = u8::try_from(r.read_ue().map_err(invalid)?).map_err(invalid)?;
        let width = u16::try_from(r.read_ue().map_err(invalid)?).map_err(invalid)?;
        let height = u16::try_from(r.read_ue().map_err(invalid)?).map_err(invalid)?;
        let luma_depth = u8::try_from(r.read_ue().map_err(invalid)?).map_err(invalid)?;
        let chroma_depth = u8::try_from(r.read_ue().map_err(invalid)?).map_err(invalid)?;
        if width == 0
            || height == 0
            || u64::from(width) * u64::from(height) > MAX_PIXELS
            || chroma != 1
            || !matches!(luma_depth, 0 | 2)
            || luma_depth != chroma_depth
        {
            return Err(CodecError::Unsupported("EVC requires an 8-bit or 10-bit 4:2:0 picture within the decoder size limit".into()));
        }
        Ok(Self { profile, level, tools, chroma, width, height, luma_depth, chroma_depth })
    }
}

/// Build the ISO/IEC 14496-15:2024 EVC sample entry from the encoder configuration.
pub fn sample_entry(width: u16, height: u16, sps: &[u8], pps: &[u8]) -> Result<SampleEntry> {
    let s = Sps::parse(sps)?;
    if nal_type(pps) != Some(25) {
        return Err(invalid("missing picture parameter set"));
    }
    let mut record = vec![1, s.profile, s.level];
    for set in s.tools {
        record.extend_from_slice(&set.to_be_bytes());
    }
    record.push((s.chroma << 6) | (s.luma_depth << 3) | s.chroma_depth);
    record.extend_from_slice(&s.width.to_be_bytes());
    record.extend_from_slice(&s.height.to_be_bytes());
    record.extend_from_slice(&[3, 2]); // four-byte sample NAL lengths, two parameter-set arrays
    for (kind, bytes) in [(24, sps), (25, pps)] {
        record.push(0x80 | kind);
        record.extend_from_slice(&1_u16.to_be_bytes());
        record.extend_from_slice(&u16::try_from(bytes.len()).map_err(invalid)?.to_be_bytes());
        record.extend_from_slice(bytes);
    }
    // VisualSampleEntry fields preceding the evcC and colr boxes.
    let mut raw = vec![0; 78];
    raw[6..8].copy_from_slice(&1_u16.to_be_bytes());
    raw[24..26].copy_from_slice(&width.to_be_bytes());
    raw[26..28].copy_from_slice(&height.to_be_bytes());
    raw[28..32].copy_from_slice(&0x0048_0000_u32.to_be_bytes());
    raw[32..36].copy_from_slice(&0x0048_0000_u32.to_be_bytes());
    raw[40..42].copy_from_slice(&1_u16.to_be_bytes());
    raw[42..53].copy_from_slice(b"\x0aEVC Coding");
    raw[74..76].copy_from_slice(&24_u16.to_be_bytes());
    raw[76..78].copy_from_slice(&u16::MAX.to_be_bytes());
    raw.extend_from_slice(&u32::try_from(record.len() + 8).map_err(invalid)?.to_be_bytes());
    raw.extend_from_slice(b"evcC");
    raw.extend_from_slice(&record);
    raw.extend_from_slice(b"\x00\x00\x00\x13colrnclx\x00\x01\x00\x01\x00\x01\x00");
    Ok(SampleEntry::video(EVC1, CodecConfig::Unknown { fourcc: EVC1, raw }, width, height))
}

pub(crate) fn matches(config: &CodecConfig) -> bool {
    matches!(config, CodecConfig::Unknown { fourcc, .. } if *fourcc == EVC1)
}

struct Config {
    length_size: usize,
    nals: Vec<Vec<u8>>,
    depth: u8,
}

impl Config {
    fn parse(entry: &SampleEntry) -> Result<Self> {
        let CodecConfig::Unknown { fourcc, raw } = &entry.codec else {
            return Err(invalid("missing EVC sample entry"));
        };
        if *fourcc != EVC1 || raw.len() > MAX_CONFIGURATION {
            return Err(invalid("invalid EVC sample entry"));
        }
        let data = raw.get(78..).ok_or_else(|| invalid("truncated visual sample entry"))?;
        let mut record = None;
        for item in boxes(data) {
            let item = item.map_err(invalid)?;
            if item.kind.0 == *b"evcC" {
                record = Some(item.payload);
                break;
            }
        }
        let mut r = Reader::labeled(record.ok_or_else(|| invalid("missing evcC box"))?, "EVCDecoderConfigurationRecord");
        if r.u8().map_err(invalid)? != 1 {
            return Err(invalid("unsupported evcC version"));
        }
        r.skip(15).map_err(invalid)?;
        let length_size = usize::from(r.u8().map_err(invalid)? & 3) + 1;
        if length_size == 3 {
            return Err(invalid("invalid sample NAL length"));
        }
        let arrays = r.u8().map_err(invalid)?;
        let mut nals = Vec::new();
        let mut depth = None;
        for _ in 0..arrays {
            let kind = r.u8().map_err(invalid)? & 63;
            let count = usize::from(r.u16().map_err(invalid)?);
            if nals.len() + count > 256 {
                return Err(invalid("too many parameter sets"));
            }
            for _ in 0..count {
                let n = usize::from(r.u16().map_err(invalid)?);
                let nal = r.bytes(n).map_err(invalid)?;
                if !matches!(kind, 24 | 25 | 26 | 28) {
                    continue;
                }
                if nal_type(nal) != Some(kind) {
                    return Err(invalid("parameter set type does not match its array"));
                }
                if kind == 24 {
                    let sps = Sps::parse(nal)?;
                    let bits = sps.luma_depth + 8;
                    if depth.replace(bits).is_some_and(|old| old != bits) {
                        return Err(invalid("varying sample depths in one configuration"));
                    }
                }
                nals.push(nal.to_vec());
            }
        }
        Ok(Self { length_size, nals, depth: depth.ok_or_else(|| invalid("missing sequence parameter set"))? })
    }
}

struct DecodedGop {
    first: usize,
    end: usize,
    order: Vec<usize>,
    picture: File,
    depth: u8,
    _files: tempfile::TempDir,
}

pub(crate) struct Playback {
    cache: Mutex<Option<DecodedGop>>,
    pub(crate) rotation: u8,
    crop: Option<Region>,
}

impl Playback {
    pub(crate) fn new(rotation: u8, crop: Option<Region>) -> Self {
        Self { cache: Mutex::new(None), rotation, crop }
    }

    pub(crate) fn frame(&self, track: &Track, at: i64, color: ColorInfo, read: impl Fn(usize) -> Result<Vec<u8>>) -> Result<VideoFrame> {
        let index = track.sample_at_presentation_time(at).ok_or_else(|| invalid("no EVC picture at the requested time"))?;
        let entry = track.entries.first().ok_or_else(|| invalid("missing sample entry"))?;
        let vp = entry.video.as_ref().ok_or_else(|| invalid("missing visual sample entry dimensions"))?;
        let (w, h) = (usize::from(vp.width), usize::from(vp.height));
        if w == 0 || h == 0 || (w as u64) * (h as u64) > MAX_PIXELS {
            return Err(invalid("invalid EVC picture dimensions"));
        }
        let (y, c) = (w * h, w.div_ceil(2) * h.div_ceil(2));
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.as_ref().is_none_or(|g| !(g.first..g.end).contains(&index)) {
            *cache = Some(decode_gop(track, entry, index, y + 2 * c, read)?);
        }
        let g = cache.as_mut().ok_or_else(|| invalid("EVC decoder returned no pictures"))?;
        let position = g.order.iter().position(|&i| i == index).ok_or_else(|| invalid("decoded group is missing the requested picture"))?;
        let (bytes_per_sample, depth) = (if g.depth == 8 { 1 } else { 2 }, g.depth);
        let frame_bytes = (y + 2 * c) * bytes_per_sample;
        g.picture.seek(SeekFrom::Start(position as u64 * frame_bytes as u64)).map_err(invalid)?;
        let mut take_plane = |size: usize| -> Result<Vec<u8>> {
            let mut d = vec![0; size * bytes_per_sample];
            g.picture.read_exact(&mut d).map_err(invalid)?;
            Ok(d)
        };
        let planes = [take_plane(y)?, take_plane(c)?, take_plane(c)?];
        let data = if bytes_per_sample == 1 {
            PixelData::Yuv8 { planes: planes.map(Arc::new), chroma: Chroma::C420, alpha: None }
        } else {
            let planes = planes.map(|d| Arc::new(d.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect()));
            PixelData::Yuv16 { planes, bits: u32::from(depth), chroma: Chroma::C420, alpha: None }
        };
        let pts = track.samples.get(index).ok_or_else(|| invalid("sample index out of range"))?.pts.saturating_add(track.edit_offset);
        let frame = VideoFrame {
            width: w as u32,
            height: h as u32,
            color,
            par: vp.pixel_aspect.unwrap_or((1, 1)),
            pts: Tick::from_units(pts, i64::from(track.timescale)),
            data,
        };
        Ok(if let Some(crop) = self.crop { frame.cropped(crop) } else { frame })
    }
}

fn decode_gop(track: &Track, entry: &SampleEntry, index: usize, picture_samples: usize, read: impl Fn(usize) -> Result<Vec<u8>>) -> Result<DecodedGop> {
    let program = codec_tool::configured(DECODER_ENV).ok_or_else(|| CodecError::Unsupported(format!("set {DECODER_ENV} to the XEVD executable")))?;
    let cfg = Config::parse(entry)?;
    let first = track.sync_sample_before(index);
    if first > index || index >= track.samples.len() {
        return Err(invalid("invalid sync sample"));
    }
    let end = (first + 1..track.samples.len()).find(|&i| track.sync_sample_before(i) == i).unwrap_or(track.samples.len());
    let count = end - first;
    let output_size = picture_samples as u64 * if cfg.depth == 8 { 1 } else { 2 };
    let expected = output_size.checked_mul(count as u64).ok_or_else(|| invalid("decoded group size overflow"))?;
    let files = codec_tool::scratch("filmcraft-evc-")?;
    let input = files.path().join("input.evc");
    let output = files.path().join("output.yuv");
    let mut stream = BufWriter::new(File::create(&input).map_err(invalid)?);
    let mut write = |n: &[u8]| -> Result<()> {
        stream.write_all(&u32::try_from(n.len()).map_err(invalid)?.to_be_bytes()).map_err(invalid)?;
        stream.write_all(n).map_err(invalid)
    };
    for nal in &cfg.nals {
        write(nal)?;
    }
    for sample in first..end {
        if filmcraft_media::cancel::cancelled() {
            return Err(CodecError::Cancelled);
        }
        let size = track.samples.get(sample).ok_or_else(|| invalid("sample index out of range"))?.size;
        if size as usize > MAX_PACKET {
            return Err(invalid("EVC sample exceeds the compressed-packet limit"));
        }
        let data = read(sample)?;
        let nals = length_prefixed_nals(&data, cfg.length_size).map_err(invalid)?;
        for nal in nals {
            if nal_type(nal) == Some(24) {
                let _ = Sps::parse(nal)?;
            }
            write(nal)?;
        }
    }
    stream.flush().map_err(invalid)?;
    drop(stream);
    let count = count.to_string();
    let bits = cfg.depth.to_string();
    let args = [
        OsStr::new("-i"),
        input.as_os_str(),
        OsStr::new("-o"),
        output.as_os_str(),
        OsStr::new("--frames"),
        OsStr::new(&count),
        OsStr::new("--output-bit-depth"),
        OsStr::new(&bits),
        OsStr::new("-v"),
        OsStr::new("0"),
    ];
    codec_tool::run(&program, files.path(), &args, filmcraft_media::cancel::cancelled)?;
    let picture = File::open(&output).map_err(invalid)?;
    if picture.metadata().map_err(invalid)?.len() != expected {
        return Err(invalid("XEVD output does not match the sample count and picture dimensions"));
    }
    let mut order: Vec<_> = (first..end).collect();
    order.sort_unstable_by_key(|&i| track.samples[i].pts);
    Ok(DecodedGop { first, end, order, picture, depth: cfg.depth, _files: files })
}
