//! ISO/IEC 14496-15 LCEVC video tracks backed by the LCEVC Test Model decoder.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};

use filmcraft_bitstream::{length_prefixed_nals, unescape_rbsp};
use filmcraft_color::ColorInfo;
use filmcraft_frame::{Chroma, PixelData, Region, VideoFrame};
use filmcraft_isobmff::boxes::{Reader, boxes};
use filmcraft_isobmff::{CodecConfig, FourCc, SampleEntry, Track};
use filmcraft_time::Tick;

use crate::{CodecError, Result, codec_tool, hw::NalStreamInfo, make_video_decoder};

pub const ENCODER_ENV: &str = "FILMCRAFT_LCEVC_ENCODER";
pub const DECODER_ENV: &str = "FILMCRAFT_LCEVC_DECODER";
pub const MAX_GOP_FRAMES: usize = 120;
pub const MAX_SAMPLE_BYTES: usize = 64 << 20;
const MAX_PIXELS: usize = 8192 * 4320;
const LVC1: FourCc = FourCc(*b"lvc1");

fn invalid(e: impl std::fmt::Display) -> CodecError {
    CodecError::Container(format!("LCEVC: {e}"))
}

/// LCEVC picture NALs emitted by the reference model in AVC Annex B carriage.
pub fn sync_nal(nal: &[u8]) -> Option<bool> {
    match nal.get(..2)? {
        [0x79, 0xff] => Some(false),
        [0x7b, 0xff] => Some(true),
        _ => None,
    }
}

pub(crate) fn matches(entry: &SampleEntry) -> bool {
    entry.format == LVC1
}

/// An MP4 visual sample entry whose sequence and global configurations travel at each IDR.
pub fn sample_entry(width: u16, height: u16, first_nal: &[u8]) -> Result<SampleEntry> {
    if sync_nal(first_nal) != Some(true) {
        return Err(invalid("first enhancement sample is not an IDR"));
    }
    let config = unescape_rbsp(&first_nal[2..]);
    // ISO/IEC 23094-2 §7.3.3-4. The model writes a two-byte sequence configuration
    // as the first block of this IDR. Its first byte contains the profile and level.
    let Some([0x40, profile_level, _, ..]) = config.get(..) else {
        return Err(invalid("expected a sequence configuration at the first IDR"));
    };
    if profile_level >> 4 == 15 || profile_level & 15 == 15 {
        return Err(invalid("extended profile and level are not supported"));
    }
    let mut record = vec![1, profile_level >> 4, profile_level & 15, 0x40, 0xff];
    record.extend_from_slice(&u32::from(width).to_be_bytes());
    record.extend_from_slice(&u32::from(height).to_be_bytes());
    record.extend_from_slice(&[0xff, 0]); // all configuration blocks in stream, zero config NAL arrays
    let mut raw = vec![0; 78];
    raw[6..8].copy_from_slice(&1_u16.to_be_bytes());
    raw[24..26].copy_from_slice(&width.to_be_bytes());
    raw[26..28].copy_from_slice(&height.to_be_bytes());
    raw[28..32].copy_from_slice(&0x0048_0000_u32.to_be_bytes());
    raw[32..36].copy_from_slice(&0x0048_0000_u32.to_be_bytes());
    raw[40..42].copy_from_slice(&1_u16.to_be_bytes());
    raw[42..55].copy_from_slice(b"\x0cLCEVC Coding");
    raw[74..76].copy_from_slice(&24_u16.to_be_bytes());
    raw[76..78].copy_from_slice(&u16::MAX.to_be_bytes());
    raw.extend_from_slice(&u32::try_from(record.len() + 8).map_err(invalid)?.to_be_bytes());
    raw.extend_from_slice(b"lvcC");
    raw.extend_from_slice(&record);
    raw.extend_from_slice(b"\x00\x00\x00\x13colrnclx\x00\x01\x00\x01\x00\x01\x00");
    Ok(SampleEntry::video(LVC1, CodecConfig::Unknown { fourcc: LVC1, raw }, width, height))
}

struct Config {
    width: usize,
    height: usize,
    length_size: usize,
    nals: Vec<Vec<u8>>,
}

impl Config {
    fn parse(entry: &SampleEntry) -> Result<Self> {
        let CodecConfig::Unknown { fourcc, raw } = &entry.codec else {
            return Err(invalid("missing LCEVC sample entry"));
        };
        if *fourcc != LVC1 || raw.len() > (256 << 10) {
            return Err(invalid("invalid LCEVC sample entry"));
        }
        let mut config = None;
        for item in boxes(raw.get(78..).ok_or_else(|| invalid("truncated visual sample entry"))?) {
            let item = item.map_err(invalid)?;
            if item.kind.0 == *b"lvcC" {
                config = Some(item.payload);
                break;
            }
        }
        let mut r = Reader::labeled(config.ok_or_else(|| invalid("missing lvcC box"))?, "LCEVCDecoderConfigurationRecord");
        if r.u8().map_err(invalid)? != 1 {
            return Err(invalid("unsupported lvcC version"));
        }
        r.skip(2).map_err(invalid)?;
        if r.u8().map_err(invalid)? != 0x40 {
            return Err(CodecError::Unsupported("LCEVC playback requires 8-bit 4:2:0 video".into()));
        }
        let length_size = usize::from(r.u8().map_err(invalid)? >> 6) + 1;
        if length_size == 3 {
            return Err(invalid("invalid enhancement sample NAL length"));
        }
        let width = r.u32().map_err(invalid)? as usize;
        let height = r.u32().map_err(invalid)? as usize;
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) || width.checked_mul(height).is_none_or(|n| n > MAX_PIXELS) {
            return Err(invalid("invalid enhancement picture dimensions"));
        }
        r.skip(1).map_err(invalid)?;
        let mut nals = Vec::new();
        for _ in 0..r.u8().map_err(invalid)? {
            r.skip(1).map_err(invalid)?;
            let count = usize::from(r.u16().map_err(invalid)?);
            if nals.len() + count > 64 {
                return Err(invalid("too many enhancement parameter sets"));
            }
            for _ in 0..count {
                let size = usize::from(r.u16().map_err(invalid)?);
                if size < 2 {
                    return Err(invalid("truncated enhancement parameter set"));
                }
                nals.push(r.bytes(size).map_err(invalid)?.to_vec());
            }
        }
        Ok(Self { width, height, length_size, nals })
    }
}

struct DecodedGop {
    first: usize,
    end: usize,
    picture: File,
    _files: tempfile::TempDir,
}

pub(crate) struct Playback {
    pub(crate) base: usize,
    pub(crate) rotation: u8,
    config: Config,
    crop: Option<Region>,
    cache: Mutex<Option<DecodedGop>>,
}

/// Find an enhancement track linked to an AVC base, including files where the enhancement
/// appears first. Unpaired tracks do not take precedence over an ordinary video track.
pub(crate) fn associated(tracks: &[Track]) -> Option<(usize, usize)> {
    tracks.iter().enumerate().find_map(|(i, t)| {
        if t.samples.is_empty() || t.timescale == 0 || !t.entries.first().is_some_and(matches) {
            return None;
        }
        let (_, base_ids) = t.references.iter().find(|(kind, ids)| kind.0 == *b"sbas" && ids.len() == 1)?;
        let base = tracks.iter().position(|base| {
            base.id == base_ids[0] && base.timescale == t.timescale && base.entries.first().is_some_and(|e| matches!(e.codec, CodecConfig::Avc(_)))
        })?;
        Some((i, base))
    })
}

impl Playback {
    pub(crate) fn new(base: usize, track: &Track, rotation: u8, crop: Option<Region>) -> Result<Self> {
        let config = Config::parse(track.entries.first().ok_or_else(|| invalid("missing enhancement track entry"))?)?;
        Ok(Self { base, rotation, config, crop, cache: Mutex::new(None) })
    }

    pub(crate) fn frame(&self, tracks: (&Track, &Track), at: i64, color: ColorInfo, read: impl Fn(bool, usize) -> Result<Vec<u8>>) -> Result<VideoFrame> {
        let (enhancement, _) = tracks;
        let i = enhancement.sample_at_presentation_time(at).ok_or_else(|| invalid("no enhancement picture at requested time"))?;
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.as_ref().is_none_or(|g| !(g.first..g.end).contains(&i)) {
            *cache = Some(decode_gop(tracks, &self.config, i, read)?);
        }
        let gop = cache.as_mut().ok_or_else(|| invalid("decoder returned no pictures"))?;
        let (w, h) = (self.config.width, self.config.height);
        let y = w * h;
        let c = y / 4;
        gop.picture.seek(SeekFrom::Start((i - gop.first) as u64 * (y + 2 * c) as u64)).map_err(invalid)?;
        let mut plane = |len| {
            let mut data = vec![0; len];
            gop.picture.read_exact(&mut data).map_err(invalid)?;
            Ok(Arc::new(data))
        };
        let pts = enhancement.samples[i].pts.saturating_add(enhancement.edit_offset);
        let frame = VideoFrame {
            width: w as u32,
            height: h as u32,
            pts: Tick::from_units(pts, i64::from(enhancement.timescale)),
            color,
            par: enhancement.entries.first().and_then(|e| e.video.as_ref()).and_then(|v| v.pixel_aspect).unwrap_or((1, 1)),
            data: PixelData::Yuv8 { planes: [plane(y)?, plane(c)?, plane(c)?], chroma: Chroma::C420, alpha: None },
        };
        Ok(if let Some(crop) = self.crop { frame.cropped(crop) } else { frame })
    }
}

/// Reassemble a closed group with the exact decoded base pictures expected by the test model.
/// The scratch files keep decoded groups off the heap, including when media is 4K.
fn decode_gop(tracks: (&Track, &Track), config: &Config, index: usize, read: impl Fn(bool, usize) -> Result<Vec<u8>>) -> Result<DecodedGop> {
    let program = codec_tool::configured(DECODER_ENV).ok_or_else(|| CodecError::Unsupported(format!("set {DECODER_ENV} to ModelDecoder")))?;
    let (enhancement, base) = tracks;
    let first = enhancement.sync_sample_before(index);
    let end = (first + 1..enhancement.samples.len()).find(|&i| enhancement.sync_sample_before(i) == i).unwrap_or(enhancement.samples.len());
    if first > index || index >= end || end - first > MAX_GOP_FRAMES {
        return Err(invalid("invalid or oversized group of pictures"));
    }
    let entry = base.entries.first().ok_or_else(|| invalid("missing base sample entry"))?;
    let avc = NalStreamInfo::from_entry(entry).ok_or_else(|| invalid("expected an AVC base layer"))??;
    let base_size = (avc.crop.2, avc.crop.3);
    if avc.chroma_format_idc != 1
        || avc.bit_depth_luma != 8
        || avc.bit_depth_chroma != 8
        || avc.interlaced
        || base_size != (config.width as u32 / 2, config.height as u32 / 2)
    {
        return Err(CodecError::Unsupported("LCEVC playback requires a progressive 8-bit 4:2:0 AVC base at half width and height".into()));
    }
    let elapsed = enhancement.samples[first].pts.saturating_add(enhancement.edit_offset).saturating_sub(base.edit_offset);
    let base_first = base.sample_at_presentation_time(elapsed).ok_or_else(|| invalid("missing matching AVC base picture"))?;
    if base.sync_sample_before(base_first) != base_first {
        return Err(invalid("enhancement and base tracks do not share the same random access point"));
    }

    let files = codec_tool::scratch("filmcraft-lcevc-")?;
    let encoded_path = files.path().join("group.lvc");
    let base_path = files.path().join("base.yuv");
    let output = files.path().join("enhanced.yuv");
    let mut stream = BufWriter::new(File::create(&encoded_path).map_err(invalid)?);
    let mut yuv = BufWriter::new(File::create(&base_path).map_err(invalid)?);
    let mut decoder = make_video_decoder(entry)?;
    let count = end - first;
    let mut decoded = 0;
    let mut append_base = |frames: Vec<crate::video::DecodedFrame>| -> Result<()> {
        for frame in frames {
            let b = base.samples.get(base_first + decoded).filter(|_| decoded < count).ok_or_else(|| invalid("AVC decoder returned too many pictures"))?;
            let PixelData::Yuv8 { planes, chroma: Chroma::C420, .. } = &frame.frame.data else {
                return Err(invalid("AVC decoder returned an unexpected pixel format"));
            };
            let y = base_size.0 as usize * base_size.1 as usize;
            if frame.pts != b.pts || (frame.frame.width, frame.frame.height) != base_size || planes.iter().map(|plane| plane.len()).ne([y, y / 4, y / 4]) {
                return Err(invalid("AVC decoder returned a picture with an unexpected size or timestamp"));
            }
            for plane in planes {
                yuv.write_all(plane).map_err(invalid)?;
            }
            decoded += 1;
        }
        Ok(())
    };
    for (n, enh) in enhancement.samples[first..end].iter().enumerate() {
        if filmcraft_media::cancel::cancelled() {
            return Err(CodecError::Cancelled);
        }
        let b = base.samples.get(base_first + n).ok_or_else(|| invalid("incomplete AVC base group"))?;
        if b.description_index != 1
            || enh.description_index != 1
            || b.size as usize > MAX_SAMPLE_BYTES
            || enh.size as usize > MAX_SAMPLE_BYTES
            || b.pts.saturating_add(base.edit_offset) != enh.pts.saturating_add(enhancement.edit_offset)
        {
            return Err(invalid("unaligned sample descriptions or times in the base and enhancement tracks"));
        }
        let base_sample = read(true, base_first + n)?;
        let enh_sample = read(false, first + n)?;
        let enhancement_nals = length_prefixed_nals(&enh_sample, config.length_size).map_err(invalid)?;
        let base_nals = length_prefixed_nals(&base_sample, avc.length_size).map_err(invalid)?;
        if !enhancement_nals.iter().any(|nal| sync_nal(nal) == Some(n == 0)) {
            return Err(invalid("missing enhancement picture NAL"));
        }
        if n == 0 && !base_nals.iter().any(|nal| nal.first().is_some_and(|&b| b & 31 == 5)) {
            return Err(invalid("base sync sample has no IDR"));
        }

        write_annexb(&mut stream, &[0x09, 0xf0])?;
        if n == 0 {
            for nal in &avc.parameter_sets {
                write_annexb(&mut stream, nal)?;
            }
            for nal in &config.nals {
                write_annexb(&mut stream, nal)?;
            }
        }
        for nal in enhancement_nals {
            write_annexb(&mut stream, nal)?;
        }
        for nal in base_nals.into_iter().filter(|n| n.first().is_some_and(|&b| !matches!(b & 31, 7..=9))) {
            write_annexb(&mut stream, nal)?;
        }

        append_base(decoder.decode(&base_sample, b.pts)?)?;
    }
    append_base(decoder.flush())?;
    if decoded != count {
        return Err(invalid("AVC decoder did not reconstruct every base picture"));
    }
    stream.flush().map_err(invalid)?;
    yuv.flush().map_err(invalid)?;
    drop((stream, yuv));
    let limit = format!("--limit={count}");
    let args = [
        OsStr::new("--base_encoder=avc"),
        OsStr::new("--encapsulation=nal"),
        OsStr::new("--dithering_switch=false"),
        OsStr::new("--input_file=group.lvc"),
        OsStr::new("--base_yuv=base.yuv"),
        OsStr::new("--output_file=enhanced.yuv"),
        OsStr::new(&limit),
    ];
    codec_tool::run(&program, files.path(), &args, filmcraft_media::cancel::cancelled)?;
    let picture = File::open(output).map_err(invalid)?;
    let expected = (config.width * config.height * 3 / 2) as u64 * count as u64;
    if picture.metadata().map_err(invalid)?.len() != expected {
        return Err(invalid("decoded LCEVC group does not match its dimensions and sample count"));
    }
    Ok(DecodedGop { first, end, picture, _files: files })
}

fn write_annexb(out: &mut impl Write, nal: &[u8]) -> Result<()> {
    out.write_all(&[0, 0, 0, 1]).and_then(|()| out.write_all(nal)).map_err(invalid)
}
