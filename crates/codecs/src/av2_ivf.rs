//! AV2 in IVF, indexed by presentation time and decoded through the shared GOP cache.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;

use filmcraft_color::ColorInfo;
use filmcraft_frame::{AudioBuffer, Chroma, PixelData, VideoFrame};
use filmcraft_media::reader::{ByteReader, MemReader, read_range};
use filmcraft_media::{FrameRequest, MediaError, MediaInfo, MediaKind, MediaSource, SharedReader, SharedSource, VideoStreamInfo};
use filmcraft_time::{FrameRate, Tick};
use nanocodec::av2::general::{decoder::Decoder, frame_header::obu_type, sequence};
use nanocodec::av2::obu;
use nanocodec::common::{PlaneIndex, ShownPicture};

use crate::codec_worker::CodecWorker;
use crate::gop::{GopCache, VideoSamples, open_gop_sync};
use crate::{CodecError, DecodedFrame, Result, VideoDecoder};

const MAX_PACKET: u32 = 64 << 20;
const MAX_SAMPLES: usize = 4_000_000;
const MAX_PIXELS: u64 = 1 << 26;
const MAX_BUFFERED: usize = 64;
const SEQUENCE_HEADER: u8 = 1;

fn container(error: impl std::fmt::Display) -> CodecError {
    CodecError::Container(format!("AV2 IVF: {error}"))
}

fn decode_error(error: impl std::fmt::Display) -> CodecError {
    CodecError::Decode(format!("AV2: {error}"))
}

fn sniff(head: &[u8]) -> bool {
    head.starts_with(b"DKIF") && head.get(8..12) == Some(b"AV02")
}

/// Find a self-contained sync sample without loading its compressed picture.
/// AV2 v1.0.0 Annex B prefixes each OBU with its LEB128 byte count.
fn sync_packet(reader: &dyn ByteReader, mut at: u64, end: u64) -> Result<bool> {
    let mut has_sequence = false;
    for _ in 0..64 {
        if at == end {
            break;
        }
        let mut head = [0; 9];
        let bytes = (end - at).min(head.len() as u64) as usize;
        reader.read_at(at, &mut head[..bytes]).map_err(container)?;
        let mut size = 0u64;
        let mut header = None;
        for (i, &value) in head[..bytes.min(8)].iter().enumerate() {
            size |= u64::from(value & 127) << (7 * i);
            if value & 128 == 0 {
                header = Some(i + 1);
                break;
            }
        }
        let prefix = header.ok_or_else(|| container("invalid OBU length"))?;
        let stop = at.checked_add(prefix as u64).and_then(|p| p.checked_add(size)).filter(|&p| p <= end);
        let Some(next) = stop.filter(|_| size != 0 && prefix < bytes) else {
            return Err(container("truncated OBU"));
        };
        let kind = (head[prefix] >> 2) & 31;
        if kind == obu_type::CLOSED_LOOP_KEY {
            return Ok(has_sequence);
        }
        has_sequence |= kind == SEQUENCE_HEADER;
        at = next;
    }
    Ok(false)
}

#[derive(Clone, Copy)]
struct Sample {
    offset: u64,
    bytes: u32,
    pts: i64,
    sync: usize,
}

struct Av2Ivf {
    info: MediaInfo,
    reader: SharedReader,
    samples: Vec<Sample>,
    display: Vec<(i64, usize)>,
    rate: FrameRate,
    video: GopCache,
}

impl Av2Ivf {
    fn open(name: &str, reader: SharedReader) -> Result<Self> {
        let mut hdr = [0; 32];
        reader.read_at(0, &mut hdr).map_err(container)?;
        if !sniff(&hdr) || hdr[4..6] != [0, 0] {
            return Err(container("unsupported IVF header"));
        }
        let word = |at| u16::from_le_bytes([hdr[at], hdr[at + 1]]);
        let field = |at| u32::from_le_bytes([hdr[at], hdr[at + 1], hdr[at + 2], hdr[at + 3]]);
        let (width, height) = (u32::from(word(12usize)), u32::from(word(14usize)));
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
            return Err(container("invalid picture dimensions"));
        }
        let (num, den) = (i64::from(field(16usize)), i64::from(field(20usize)));
        if num <= 0 || den <= 0 {
            return Err(container("missing time base"));
        }
        let rate = FrameRate::new(num, den);
        let len = reader.len();
        let mut at = u64::from(word(6usize));
        if !(32..=len).contains(&at) {
            return Err(container("invalid header size"));
        }
        let mut samples = Vec::new();
        let mut sync = 0;
        let mut frame_header = [0u8; 12];
        while at < len {
            if samples.len() == MAX_SAMPLES {
                return Err(container("too many samples in the index"));
            }
            reader.read_at(at, &mut frame_header).map_err(container)?;
            let [a, b, c, d, t0, t1, t2, t3, t4, t5, t6, t7] = frame_header;
            let bytes = u32::from_le_bytes([a, b, c, d]);
            let pts = i64::try_from(u64::from_le_bytes([t0, t1, t2, t3, t4, t5, t6, t7])).map_err(container)?;
            if bytes == 0 || bytes > MAX_PACKET {
                return Err(container("invalid packet size"));
            }
            let offset = at.checked_add(12).ok_or_else(|| container("frame offset overflow"))?;
            let end = offset.checked_add(u64::from(bytes)).filter(|&p| p <= len).ok_or_else(|| container("truncated packet"))?;
            if sync_packet(reader.as_ref(), offset, end)? {
                sync = samples.len();
            }
            samples.push(Sample { offset, bytes, pts, sync });
            at = end;
        }
        let start = samples.iter().map(|s| s.pts).min().ok_or_else(|| container("no complete frames"))?;
        for sample in &mut samples {
            sample.pts -= start;
        }
        let mut display: Vec<_> = samples.iter().enumerate().map(|(i, s)| (s.pts, i)).collect();
        display.sort_unstable();
        let last = display.last().ok_or_else(|| container("no presentation times"))?.0;
        let duration = (i128::from(last) + 1)
            .checked_mul(i128::from(den) * i128::from(filmcraft_time::TICKS_PER_SECOND))
            .ok_or_else(|| container("time base overflows the timeline"))?
            / i128::from(num);
        let duration = Tick(i64::try_from(duration).map_err(container)?);
        let info = MediaInfo {
            name: name.into(),
            kind: MediaKind::Movie,
            duration,
            video: Some(VideoStreamInfo {
                width,
                height,
                frame_rate: rate,
                par: (1, 1),
                codec: "AV2".into(),
                pixel_format: "YUV 4:2:0 8-bit".into(),
                color: ColorInfo::REC709,
                has_alpha: false,
                bitrate: None,
                hdr: None,
                color_assumed: None,
            }),
            audio_streams: Vec::new(),
            container: "IVF".into(),
            start_timecode: None,
            file_size: Some(len),
        };
        Ok(Self { info, reader, samples, display, rate, video: GopCache::new(None) })
    }
}

impl VideoSamples for Av2Ivf {
    fn count(&self) -> usize {
        self.samples.len()
    }
    fn pts(&self, i: usize) -> i64 {
        self.samples.get(i).map_or(0, |s| s.pts)
    }
    fn sync_before(&self, i: usize) -> usize {
        let key = |i: usize| self.samples.get(i).map_or(0, |s| s.sync);
        open_gop_sync(i, key, |i, key| self.pts(i) < self.pts(key))
    }
    fn sample_at(&self, t: i64) -> Option<usize> {
        self.display.get(self.display.partition_point(|&(pts, _)| pts <= t).saturating_sub(1)).map(|p| p.1)
    }
    fn read(&self, i: usize) -> Result<Vec<u8>> {
        let s = self.samples.get(i).ok_or_else(|| container("invalid frame index"))?;
        read_range(self.reader.as_ref(), s.offset, s.bytes as usize).map_err(container)
    }
    fn sample_size(&self, i: usize) -> Option<u64> {
        self.samples.get(i).map(|s| u64::from(s.bytes))
    }
    fn make_decoder(&self) -> Result<Box<dyn VideoDecoder>> {
        let worker = CodecWorker::start("filmcraft-av2-decode", || Ok(Av2State::default())).map_err(decode_error)?;
        Ok(Box::new(Av2Decoder(worker)))
    }
}

impl MediaSource for Av2Ivf {
    fn info(&self) -> &MediaInfo {
        &self.info
    }
    fn video_frame(&self, req: FrameRequest) -> std::result::Result<Arc<VideoFrame>, MediaError> {
        let stamp = crate::gop::lookup_time(req.time, self.rate.den, self.rate.num, self.rate, true);
        Ok(self.video.frame(self, stamp)?)
    }
    fn audio(&self, _start: i64, _frames: usize, _sample_rate: u32) -> std::result::Result<AudioBuffer, MediaError> {
        Err(MediaError::NoStream("audio"))
    }
}

fn copy_frame(picture: ShownPicture<'_>, pts: i64) -> Result<DecodedFrame> {
    let (w, h) = (picture.width(), picture.height());
    if w == 0 || h == 0 || (w as u64).saturating_mul(h as u64) > MAX_PIXELS {
        return Err(decode_error("decoded picture exceeds its size limit"));
    }
    let copy = |index, w, h| -> Result<Arc<Vec<u8>>> {
        let plane = picture.plane(index);
        if (plane.width(), plane.height()) != (w, h) {
            return Err(CodecError::Unsupported("AV2 IVF requires 8-bit 4:2:0 pictures".into()));
        }
        let mut data = Vec::new();
        data.try_reserve_exact(w * h).map_err(decode_error)?;
        for row in 0..h {
            data.extend_from_slice(plane.row(row));
        }
        Ok(Arc::new(data))
    };
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let pixels = [copy(PlaneIndex::Y, w, h)?, copy(PlaneIndex::U, cw, ch)?, copy(PlaneIndex::V, cw, ch)?];
    let frame = VideoFrame {
        width: w as u32,
        height: h as u32,
        data: PixelData::Yuv8 { planes: pixels, chroma: Chroma::C420, alpha: None },
        color: ColorInfo::REC709,
        par: (1, 1),
        pts: Tick::ZERO,
    };
    Ok(DecodedFrame { pts, frame, draft: false })
}

#[derive(Default)]
struct Av2State {
    decoder: Decoder,
    times: BinaryHeap<Reverse<i64>>,
}

impl Av2State {
    fn decode(&mut self, data: &[u8], pts: i64) -> Result<Vec<DecodedFrame>> {
        let mut rest = data;
        while !rest.is_empty() {
            let (obu, next) = obu::parse(rest).map_err(decode_error)?;
            rest = next;
            if obu.header.obu_type == SEQUENCE_HEADER {
                let seq = sequence::parse(obu.payload).map_err(decode_error)?;
                if u64::from(seq.max_width) * u64::from(seq.max_height) > MAX_PIXELS {
                    return Err(decode_error("sequence dimensions exceed the decoder limit"));
                }
            }
        }
        if self.times.len() == MAX_BUFFERED {
            return Err(decode_error("too many pictures waiting for display"));
        }
        self.times.push(Reverse(pts));
        self.decoder.decode_unit(data).map_err(decode_error)?;
        self.collect()
    }

    fn collect(&mut self) -> Result<Vec<DecodedFrame>> {
        let mut output = Vec::new();
        while self.decoder.next_output() {
            let Reverse(pts) = self.times.pop().ok_or_else(|| decode_error("extra pictures in the temporal unit"))?;
            let picture = self.decoder.shown().ok_or_else(|| decode_error("decoder did not return a picture"))?;
            output.push(copy_frame(picture, pts)?);
        }
        Ok(output)
    }
}

struct Av2Decoder(CodecWorker<Av2State>);

impl VideoDecoder for Av2Decoder {
    fn decode(&mut self, data: &[u8], pts: i64) -> Result<Vec<DecodedFrame>> {
        let data = data.to_vec();
        self.0.call(move |s| s.decode(&data, pts)).map_err(decode_error)?
    }
    fn flush(&mut self) -> Vec<DecodedFrame> {
        self.0
            .call(|s| {
                s.decoder.flush();
                s.collect()
            })
            .map_err(decode_error)
            .and_then(|r| r)
            .unwrap_or_else(|e| {
                log::warn!("{e}");
                Vec::new()
            })
    }
    fn reset(&mut self) {
        let _ = self.0.call(|s| *s = Av2State::default());
    }
    fn name(&self) -> &str {
        "AV2 (software)"
    }
}

pub(crate) fn opener(name: &str, bytes: Arc<[u8]>) -> Option<std::result::Result<SharedSource, MediaError>> {
    if !sniff(&bytes) {
        return None;
    }
    Some(Av2Ivf::open(name, Arc::new(MemReader(bytes))).map(|s| Arc::new(s) as SharedSource).map_err(Into::into))
}

pub(crate) fn reader_opener(name: &str, head: &[u8], reader: &SharedReader) -> Option<std::result::Result<SharedSource, MediaError>> {
    if !sniff(head) {
        return None;
    }
    Some(Av2Ivf::open(name, reader.clone()).map(|s| Arc::new(s) as SharedSource).map_err(Into::into))
}
