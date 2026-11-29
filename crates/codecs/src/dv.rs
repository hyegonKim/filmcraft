//! DV25 DIF framing and 16-bit embedded PCM (IEC 61834-2:1998 and IEC 61834-4:1998).
//! Each picture is independently accessible. Audio frame boundaries come from AAUX, including
//! unlocked recordings whose sample counts differ from the nominal video cadence.

mod video;
#[cfg(test)]
mod video_tests;

use std::sync::{Arc, Mutex};

use filmcraft_color::{ColorAssumed, ColorInfo, Matrix, Primaries, Range, Transfer};
use filmcraft_frame::{AudioBuffer, Chroma, PixelData, VideoFrame};
use filmcraft_media::{AudioStreamInfo, FrameRequest, MediaError, MediaInfo, MediaKind, MediaSource, Result, SharedReader, SharedSource, VideoStreamInfo};
use filmcraft_time::FrameRate;

pub const WIDTH: u32 = 720;
pub const EXPORT_AUDIO_RATE: u32 = 48_000;
const BLOCK: usize = 80;
const SEQUENCE: usize = 150 * BLOCK;
const AUDIO_BLOCKS: usize = 9;
// A complete index at this limit occupies 32 MB and covers over 37 hours of DV25.
const MAX_FRAMES: usize = 4_000_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Dv25 {
    Ntsc,
    Pal,
}

impl Dv25 {
    pub fn from_rate(rate: FrameRate) -> Option<Self> {
        match (rate.num, rate.den) {
            (30_000, 1001) => Some(Self::Ntsc),
            (25, 1) => Some(Self::Pal),
            _ => None,
        }
    }

    /// Choose the closer tape standard for a sequence that did not request one explicitly.
    pub fn default_for(rate: FrameRate) -> Self {
        if (24.0..=26.0).contains(&rate.as_f64()) || rate == FrameRate::new(50, 1) { Self::Pal } else { Self::Ntsc }
    }

    const fn sequences(self) -> usize {
        match self {
            Self::Ntsc => 10,
            Self::Pal => 12,
        }
    }

    pub const fn frame_bytes(self) -> usize {
        self.sequences() * SEQUENCE
    }

    pub const fn height(self) -> u32 {
        match self {
            Self::Ntsc => 480,
            Self::Pal => 576,
        }
    }

    pub fn rate(self) -> FrameRate {
        match self {
            Self::Ntsc => FrameRate::new(30_000, 1001),
            Self::Pal => FrameRate::new(25, 1),
        }
    }

    pub const fn pixel_aspect(self, wide: bool) -> (u32, u32) {
        match (self, wide) {
            (Self::Ntsc, false) => (8, 9),
            (Self::Ntsc, true) => (32, 27),
            (Self::Pal, false) => (16, 15),
            (Self::Pal, true) => (64, 45),
        }
    }

    /// The locked 48 kHz cadence, five frames per NTSC cycle.
    pub const fn export_samples(self, index: usize) -> usize {
        match self {
            Self::Ntsc if index.is_multiple_of(5) => 1600,
            Self::Ntsc => 1602,
            Self::Pal => 1920,
        }
    }

    fn sample_limits(self, rate: u32) -> Result<(usize, usize)> {
        match (self, rate) {
            (Self::Ntsc, 48_000) => Ok((1580, 1620)),
            (Self::Ntsc, 44_100) => Ok((1452, 1489)),
            (Self::Ntsc, 32_000) => Ok((1053, 1080)),
            (Self::Pal, 48_000) => Ok((1896, 1944)),
            (Self::Pal, 44_100) => Ok((1742, 1786)),
            (Self::Pal, 32_000) => Ok((1264, 1296)),
            _ => Err(invalid("invalid audio sample rate")),
        }
    }

    fn nominal_samples(self, index: usize, rate: u32) -> usize {
        let frame_rate = self.rate();
        let pos = |n| (n as u64 * frame_rate.den as u64 * u64::from(rate)) / frame_rate.num as u64;
        (pos(index + 1) - pos(index)) as usize
    }

    fn frame_header(self, frame: &[u8]) -> Result<()> {
        if frame.len() != self.frame_bytes() || profile(frame)? != self {
            return Err(invalid("incomplete frame or changed video standard"));
        }
        for sequence in 0..self.sequences() {
            if !block_id(frame, sequence, 0, 0, 0) || (frame[sequence * SEQUENCE + 3] & 0x80 != 0) != (self == Self::Pal) {
                return Err(invalid("invalid sequence header"));
            }
        }
        Ok(())
    }
}

fn invalid(message: &str) -> MediaError {
    MediaError::Decode(format!("DV25 DIF: {message}"))
}

fn block_id(bytes: &[u8], sequence: usize, slot: usize, section: u8, index: u8) -> bool {
    let at = sequence * SEQUENCE + slot * BLOCK;
    bytes.get(at..at + 3).is_some_and(|id| id[0] >> 5 == section && id[1] >> 4 == sequence as u8 && id[1] & 8 == 0 && id[2] == index)
}

/// Test the sequence header, subcode and first VAUX block of a raw DIF frame.
pub fn sniff(bytes: &[u8]) -> bool {
    block_id(bytes, 0, 0, 0, 0) && block_id(bytes, 0, 1, 1, 0) && block_id(bytes, 0, 2, 1, 1) && block_id(bytes, 0, 3, 2, 0)
}

fn vaux(bytes: &[u8]) -> impl Iterator<Item = &[u8; 5]> {
    bytes.get(3 * BLOCK..6 * BLOCK).into_iter().flat_map(|b| b.as_chunks::<BLOCK>().0).flat_map(|b| b[3..78].as_chunks::<5>().0)
}

fn profile(bytes: &[u8]) -> Result<Dv25> {
    if !sniff(bytes) {
        return Err(invalid("missing initial DIF headers"));
    }
    let pal = bytes[3] & 0x80 != 0;
    let apt = bytes[4] & 7;
    // ST 314 DV25 and IEC DV25 share the same 525/60 framing and 4:1:1 sampling.
    // On 625/50, APT one instead distinguishes DVCPRO's 4:1:1 from DV25's 4:2:0.
    let sd_profile = apt == 0 || (!pal && apt == 1);
    if !sd_profile || vaux(bytes).any(|pack| pack[0] == 0x60 && (pack[3] & 31 != 0 || (pack[3] & 0x20 != 0) != pal)) {
        return Err(MediaError::Unsupported("raw DV requires the IEC DV25 SD profile".into()));
    }
    Ok(if pal { Dv25::Pal } else { Dv25::Ntsc })
}

const fn audio_block(sequence: usize, index: usize) -> usize {
    sequence * SEQUENCE + (6 + 16 * index) * BLOCK
}

fn audio_spec(frame: &[u8], system: Dv25) -> Result<Option<(u32, usize)>> {
    for sequence in 0..system.sequences() {
        for block in 0..AUDIO_BLOCKS {
            let at = audio_block(sequence, block);
            let pack = &frame[at + 3..at + 8];
            if pack[0] != 0x50 || !block_id(frame, sequence, 6 + 16 * block, 3, block as u8) {
                continue;
            }
            let rate = match (pack[4] >> 3) & 7 {
                0 => 48_000,
                1 => 44_100,
                2 => 32_000,
                _ => return Err(invalid("invalid AAUX sample rate")),
            };
            if pack[4] & 7 != 0 || pack[2] & 0x60 != 0 {
                return Err(MediaError::Unsupported("raw DV audio requires two channels of 16-bit linear PCM".into()));
            }
            let (min, max) = system.sample_limits(rate)?;
            let count = min + usize::from(pack[1] & 0x3f);
            if count > max {
                return Err(invalid("AAUX sample count exceeds the DV25 frame capacity"));
            }
            return Ok(Some((rate, count)));
        }
    }
    Ok(None)
}

// IEC 61834-2 §6.7.1. Audio uses the first or second half of the DIF sequences for
// the two channels. The 72-byte audio data starts after the DIF ID and the AAUX pack.
fn audio_position(system: Dv25, n: usize, channel: usize) -> (usize, usize, usize) {
    let half = system.sequences() / 2;
    let group = half * AUDIO_BLOCKS;
    let sequence = (n / 3 + 2 * (n % 3)) % half + half * channel;
    let block = 3 * (n % 3) + (n % group) / (3 * half);
    (sequence, block, audio_block(sequence, block) + 8 + 2 * (n / group))
}

fn read_pcm(frame: &[u8], system: Dv25, n: usize, channel: usize) -> f32 {
    let (sequence, block, at) = audio_position(system, n, channel);
    if !block_id(frame, sequence, 6 + 16 * block, 3, block as u8) {
        return 0.0;
    }
    let sample = i16::from_be_bytes([frame[at], frame[at + 1]]);
    // 0x8000 is the DV error indicator, not a negative full-scale sample.
    if sample == i16::MIN { 0.0 } else { f32::from(sample) / 32_768.0 }
}

/// Encode a complete IEC DV25 DIF picture with clip-relative timecode and optional 48 kHz PCM.
pub fn encode_rgba(system: Dv25, rgba: &[u8], index: usize, audio: Option<&AudioBuffer>) -> Result<Vec<u8>> {
    let mut frame = new_frame(system);
    video::encode(system, rgba, &mut frame)?;
    put_timecode(&mut frame, system, index)?;
    put_audio(&mut frame, system, audio)?;
    Ok(frame)
}

fn new_frame(system: Dv25) -> Vec<u8> {
    let mut frame = vec![0xff; system.frame_bytes()];
    let pal = system == Dv25::Pal;
    for sequence in 0..system.sequences() {
        let id = 7 | ((sequence as u8) << 4);
        let dif = &mut frame[sequence * SEQUENCE..(sequence + 1) * SEQUENCE];
        dif[..8].copy_from_slice(&[0x1f, id, 0, if pal { 0xbf } else { 0x3f }, 0xf8, 0x78, 0x78, 0x78]);
        for slot in 1..=2 {
            let base = slot * BLOCK;
            dif[base..base + 3].copy_from_slice(&[0x3f, id, slot as u8 - 1]);
            // Six subcode sync blocks per DIF block (IEC 61834-2 §9).
            let fr = if sequence < system.sequences() / 2 { 0x80 } else { 0 };
            for sync in 0..6 {
                let start = base + 3 + 8 * sync;
                dif[start..start + 3].copy_from_slice(&[fr | 15, 0xf0 | ((slot - 1) * 6 + sync) as u8, 0xff]);
            }
        }
        for slot in 3..6 {
            let base = slot * BLOCK;
            dif[base..base + 3].copy_from_slice(&[0x56, id, slot as u8 - 3]);
            // VAUX source (SD, 525/60 or 625/50) and source control (4:3).
            dif[base + 3..base + 13].copy_from_slice(&[0x60, 0xff, 0xff, if pal { 0xe0 } else { 0xc0 }, 0xff, 0x61, 0x3f, 0xc8, 0xfc, 0xff]);
        }
        for index in 0..AUDIO_BLOCKS {
            let at = audio_block(0, index);
            dif[at..at + 3].copy_from_slice(&[0x76, id, index as u8]);
        }
        for index in 0..video::VIDEO_BLOCKS {
            let at = video::video_slot(index) * BLOCK;
            dif[at..at + 3].copy_from_slice(&[0x96, id, index as u8]);
        }
    }
    frame
}

struct SoftwareSource {
    file: File,
    info: MediaInfo,
}

impl MediaSource for SoftwareSource {
    fn info(&self) -> &MediaInfo {
        &self.info
    }

    fn video_frame(&self, request: FrameRequest) -> Result<Arc<VideoFrame>> {
        if filmcraft_media::cancel::cancelled() {
            return Err(MediaError::Cancelled);
        }
        let system = self.file.system();
        let rate = system.rate();
        let index = rate.frame_at(request.time).clamp(0, self.file.frames() as i64 - 1) as usize;
        let mut planes = video::decode(system, &self.file.picture(index)?)?;
        let chroma = if system == Dv25::Pal {
            Chroma::C420
        } else {
            // PixelData supports 4:2:2. Replicate each 4:1:1 sample into two cells.
            for plane in &mut planes[1..] {
                *plane = plane.iter().flat_map(|&sample| [sample, sample]).collect();
            }
            Chroma::C422
        };
        Ok(Arc::new(VideoFrame {
            width: WIDTH,
            height: system.height(),
            data: PixelData::Yuv8 { planes: planes.map(Arc::new), chroma, alpha: None },
            color: self.file.color(),
            par: self.file.pixel_aspect(),
            pts: rate.tick_of(index as i64),
        }))
    }

    fn audio(&self, start: i64, frames: usize, rate: u32) -> Result<AudioBuffer> {
        self.file.audio(start, frames, rate)
    }
}

/// Open a raw DV25 file using the built-in video and PCM decoders.
pub fn open_source(name: &str, reader: SharedReader) -> Result<SharedSource> {
    let file = File::open(reader)?;
    let info = file.media_info(name);
    Ok(Arc::new(SoftwareSource { file, info }))
}

pub(crate) fn reader_opener(name: &str, head: &[u8], reader: &SharedReader) -> Option<Result<SharedSource>> {
    sniff(head).then(|| open_source(name, reader.clone()))
}

/// One random-access DV25 file. Only the cumulative audio positions are indexed.
pub struct File {
    reader: SharedReader,
    system: Dv25,
    frames: usize,
    par: (u32, u32),
    audio_rate: Option<u32>,
    audio_starts: Mutex<Vec<i64>>,
}

impl File {
    pub fn open(reader: SharedReader) -> Result<Self> {
        let mut head = [0; 6 * BLOCK];
        reader.read_at(0, &mut head).map_err(|e| MediaError::Io(format!("DV25 DIF header: {e}")))?;
        let system = profile(&head)?;
        let frame_bytes = system.frame_bytes() as u64;
        let len = reader.len();
        let frames = usize::try_from(len / frame_bytes).map_err(|_| invalid("frame count overflows"))?;
        if !(1..=MAX_FRAMES).contains(&frames) || !len.is_multiple_of(frame_bytes) {
            return Err(invalid("file is truncated or exceeds the frame limit"));
        }
        let mut frame = vec![0; system.frame_bytes()];
        read_frame(&reader, system, 0, &mut frame)?;
        let par = system.pixel_aspect(vaux(&frame).find(|p| p[0] == 0x61).is_some_and(|p| p[2] & 7 == 2));
        let mut audio_rate = None;
        // Some captures start with muted or unrecorded frames. Look for an AAUX source briefly
        // without scanning the whole tape during probe.
        for index in 0..frames.min(12) {
            if index != 0 {
                read_frame(&reader, system, index, &mut frame)?;
            }
            if let Some((rate, _)) = audio_spec(&frame, system)? {
                audio_rate = Some(rate);
                break;
            }
        }
        Ok(Self { reader, system, frames, par, audio_rate, audio_starts: Mutex::new(vec![0]) })
    }

    pub const fn system(&self) -> Dv25 {
        self.system
    }

    pub const fn frames(&self) -> usize {
        self.frames
    }

    pub const fn pixel_aspect(&self) -> (u32, u32) {
        self.par
    }

    pub fn audio_info(&self) -> Option<AudioStreamInfo> {
        self.audio_rate.map(|sample_rate| AudioStreamInfo { sample_rate, channels: 2, codec: "PCM".into(), bits_per_sample: Some(16) })
    }

    fn color(&self) -> ColorInfo {
        ColorInfo {
            matrix: Matrix::Bt601,
            transfer: Transfer::Bt709,
            primaries: if self.system == Dv25::Pal { Primaries::Bt601_625 } else { Primaries::Bt601_525 },
            range: Range::Limited,
        }
    }

    pub fn media_info(&self, name: &str) -> MediaInfo {
        let frame_rate = self.system.rate();
        MediaInfo {
            name: name.into(),
            kind: MediaKind::Movie,
            duration: frame_rate.tick_of(self.frames as i64),
            video: Some(VideoStreamInfo {
                width: WIDTH,
                height: self.system.height(),
                frame_rate,
                par: self.par,
                codec: "DV25".into(),
                pixel_format: if self.system == Dv25::Pal { "YUV 4:2:0 8-bit" } else { "YUV 4:1:1 8-bit" }.into(),
                color: self.color(),
                has_alpha: false,
                bitrate: Some(25_000_000),
                hdr: None,
                color_assumed: Some(ColorAssumed::ALL),
            }),
            audio_streams: self.audio_info().into_iter().collect(),
            container: "Raw DV (DIF)".into(),
            start_timecode: None,
            file_size: Some(self.reader.len()),
        }
    }

    pub fn picture(&self, index: usize) -> Result<Vec<u8>> {
        if index >= self.frames {
            return Err(invalid("frame position exceeds the file"));
        }
        let mut frame = vec![0; self.system.frame_bytes()];
        read_frame(&self.reader, self.system, index, &mut frame)?;
        Ok(frame)
    }

    fn index_until(&self, end: i64, rate: u32, starts: &mut Vec<i64>) -> Result<()> {
        let (min, _) = self.system.sample_limits(rate)?;
        let frame_bytes = self.system.frame_bytes();
        let mut buffer = Vec::new();
        while let Some(&position) = starts.last().filter(|&&s| s < end) {
            if filmcraft_media::cancel::cancelled() {
                return Err(MediaError::Cancelled);
            }
            let index = starts.len() - 1;
            if index == self.frames {
                break;
            }
            // A remote seek grows the index in contiguous batches. A small playback request
            // reads just the frames it needs, instead of scanning multi-gigabyte tapes on open.
            let requested = (end.saturating_sub(position) as u64).div_ceil(min as u64).min(32) as usize;
            let count = (self.frames - index).min(requested);
            buffer.resize(count * frame_bytes, 0);
            self.reader.read_at(index as u64 * frame_bytes as u64, &mut buffer).map_err(|e| MediaError::Io(format!("DV25 DIF audio index: {e}")))?;
            let mut position = position;
            for (offset, frame) in buffer.chunks_exact(frame_bytes).enumerate() {
                self.system.frame_header(frame)?;
                let len = match audio_spec(frame, self.system)? {
                    Some((actual, len)) if actual == rate => len,
                    Some(_) => return Err(MediaError::Unsupported("the DV25 audio rate changes within the file".into())),
                    None => self.system.nominal_samples(index + offset, rate),
                };
                position += len as i64;
                starts.push(position);
            }
        }
        Ok(())
    }

    pub fn audio(&self, start: i64, frames: usize, rate: u32) -> Result<AudioBuffer> {
        let source_rate = self.audio_rate.ok_or(MediaError::NoStream("audio"))?;
        filmcraft_media::validate_audio_buffer_shape(2, frames)?;
        let mut out = AudioBuffer::silence(rate, 2, frames);
        let need = filmcraft_media::resample_source_frames(frames, source_rate, rate)?.checked_add(2).ok_or_else(|| invalid("audio window is too large"))?;
        filmcraft_media::validate_audio_buffer_shape(2, need)?;
        if frames == 0 {
            return Ok(out);
        }
        let origin = (i128::from(start) * i128::from(source_rate)).div_euclid(i128::from(rate));
        let base = origin.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
        let end = base.saturating_add(need as i64);
        let (_, max_count) = self.system.sample_limits(source_rate)?;
        if end <= 0 || base >= self.frames as i64 * max_count as i64 {
            return Ok(out);
        }
        let mut window = [vec![0.0; need], vec![0.0; need]];
        let mut starts = self.audio_starts.lock().unwrap_or_else(|e| e.into_inner());
        self.index_until(end, source_rate, &mut starts)?;
        let index = starts.partition_point(|&s| s <= base).saturating_sub(1);
        let mut frame = vec![0; self.system.frame_bytes()];
        for (offset, positions) in starts[index..].windows(2).enumerate() {
            if positions[0] >= end {
                break;
            }
            if filmcraft_media::cancel::cancelled() {
                return Err(MediaError::Cancelled);
            }
            read_frame(&self.reader, self.system, index + offset, &mut frame)?;
            if audio_spec(&frame, self.system)?.is_none() {
                continue;
            }
            let first = positions[0].max(base);
            let last = positions[1].min(end);
            for sample in first..last {
                let n = (sample - positions[0]) as usize;
                let target = (sample - base) as usize;
                for (channel, dst) in window.iter_mut().enumerate() {
                    dst[target] = read_pcm(&frame, self.system, n, channel);
                }
            }
        }
        drop(starts);
        filmcraft_media::resample_window_into(&window, base, source_rate, start, rate, &mut out.channels);
        Ok(out)
    }
}

fn read_frame(reader: &SharedReader, system: Dv25, index: usize, buffer: &mut [u8]) -> Result<()> {
    reader.read_at(index as u64 * system.frame_bytes() as u64, buffer).map_err(|e| MediaError::Io(format!("DV25 DIF frame {index}: {e}")))?;
    system.frame_header(buffer)
}

/// Write consecutive, clip-relative title timecodes. Empty optional subcode slots repeat the
/// title timecode so a reader can obtain it from either area of the DIF sequence.
pub(crate) fn put_timecode(frame: &mut [u8], system: Dv25, index: usize) -> Result<()> {
    let fps = if system == Dv25::Pal { 25 } else { 30 };
    let seconds = index / fps;
    let bcd = |n: usize| ((n / 10) << 4 | (n % 10)) as u8;
    let timestamp = [0x13, bcd(index % fps), 0x80 | bcd(seconds % 60), 0x80 | bcd((seconds / 60) % 60), 0xc0 | bcd((seconds / 3600) % 24)];
    for sequence in 0..system.sequences() {
        for slot in 1..=2 {
            if !block_id(frame, sequence, slot, 1, (slot - 1) as u8) {
                return Err(invalid("invalid encoded subcode block"));
            }
            let start = sequence * SEQUENCE + slot * BLOCK + 3;
            let block = frame.get_mut(start..start + 48).ok_or_else(|| invalid("incomplete subcode block"))?;
            for group in block.as_chunks_mut::<8>().0 {
                let pack = &mut group[3..];
                if matches!(pack[0], 0x13 | 0xff) {
                    pack.copy_from_slice(&timestamp);
                }
            }
        }
    }
    Ok(())
}

/// Set the AAUX and audio blocks of a complete DV25 frame. The video and subcode stay as encoded.
pub(crate) fn put_audio(frame: &mut [u8], system: Dv25, pcm: Option<&AudioBuffer>) -> Result<()> {
    system.frame_header(frame)?;
    let (minimum, maximum) = system.sample_limits(EXPORT_AUDIO_RATE)?;
    let samples = pcm.map_or(0, |buf| buf.channels.first().map_or(0, Vec::len));
    if let Some(audio) = pcm
        && (audio.sample_rate != EXPORT_AUDIO_RATE
            || !(1..=2).contains(&audio.channels.len())
            || !(minimum..=maximum).contains(&samples)
            || audio.channels.iter().any(|channel| channel.len() != samples))
    {
        return Err(invalid("the DV25 audio block must be 48 kHz PCM for one frame"));
    }
    for sequence in 0..system.sequences() {
        let source_slot = if sequence % 2 == 0 { 3 } else { 0 };
        for block in 0..AUDIO_BLOCKS {
            let at = audio_block(sequence, block);
            if !block_id(frame, sequence, 6 + 16 * block, 3, block as u8) {
                return Err(invalid("invalid encoded audio block"));
            }
            frame[at + 3..at + BLOCK].fill(0xff);
            if pcm.is_none() {
                continue;
            }
            if block == source_slot {
                let system_flag = if system == Dv25::Pal { 0x20 } else { 0 };
                let audio_mode = u8::from(sequence >= system.sequences() / 2);
                // Locked, no emphasis, two channels of 48 kHz linear PCM.
                frame[at + 3..at + 8].copy_from_slice(&[0x50, 0x40 | (samples - minimum) as u8, audio_mode, 0xc0 | system_flag, 0x80]);
            } else if block == source_slot + 1 {
                let normal_speed = if system == Dv25::Pal { 0x20 } else { 0x78 };
                frame[at + 3..at + 8].copy_from_slice(&[0x51, 0x1c, 0xcf, 0x80 | normal_speed, 0xff]);
            }
        }
    }
    if let Some(audio) = pcm {
        for channel in 0..2 {
            let plane = &audio.channels[channel.min(audio.channels.len() - 1)];
            for (n, &sample) in plane.iter().enumerate() {
                let (_, _, at) = audio_position(system, n, channel);
                let pcm = (sample * 32_768.0).round().clamp(-32_767.0, 32_767.0) as i16;
                frame[at..at + 2].copy_from_slice(&pcm.to_be_bytes());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use filmcraft_media::reader::MemReader;
    use std::sync::Arc;

    fn synthetic(system: Dv25) -> Vec<u8> {
        let mut frame = vec![0xff; system.frame_bytes()];
        for sequence in 0..system.sequences() {
            let offset = sequence * SEQUENCE;
            let id = 7 | ((sequence as u8) << 4);
            for (slot, section, index) in [(0, 0, 0), (1, 1, 0), (2, 1, 1), (3, 2, 0), (4, 2, 1), (5, 2, 2)] {
                let at = offset + slot * BLOCK;
                frame[at..at + 3].copy_from_slice(&[(section << 5) | 0x16, id, index]);
            }
            frame[offset + 3] = if system == Dv25::Pal { 0xbf } else { 0x3f };
            frame[offset + 4] = 0xf8;
            for index in 0..AUDIO_BLOCKS {
                let at = audio_block(sequence, index);
                frame[at..at + 3].copy_from_slice(&[0x76, id, index as u8]);
            }
        }
        frame
    }

    #[test]
    fn unlocked_audio_uses_its_pack_counts_when_seeking() {
        let system = Dv25::Ntsc;
        let mut bytes = Vec::new();
        let mut want = [Vec::new(), Vec::new()];
        for (index, count) in [1584, 1619, 1592, 1610].into_iter().enumerate() {
            let mut frame = synthetic(system);
            let channels = vec![vec![(index as f32 + 1.0) / 16.0; count], vec![-(index as f32 + 1.0) / 8.0; count]];
            put_audio(&mut frame, system, Some(&AudioBuffer { channels: channels.clone(), sample_rate: 48_000 })).unwrap();
            for (expected, actual) in want.iter_mut().zip(channels) {
                expected.extend(actual);
            }
            bytes.extend(frame);
        }
        let source = File::open(Arc::new(MemReader(bytes.into()))).unwrap();
        for (at, count) in [(4700, 992), (200, 4000), (1560, 54)] {
            let pcm = source.audio(at as i64, count, 48_000).unwrap();
            for (expected, plane) in want.iter().zip(pcm.channels) {
                assert_eq!(expected[at..at + count], plane);
            }
        }
    }

    #[test]
    fn truncated_or_corrupt_dif_returns_an_error_without_panicking() {
        let system = Dv25::Pal;
        let control = synthetic(system);
        assert!(File::open(Arc::new(MemReader(control.clone().into()))).is_ok());
        for end in [0, 2, 242, 480, control.len() - 1] {
            let input = Arc::new(MemReader(control[..end].into()));
            assert!(std::panic::catch_unwind(|| File::open(input).is_err()).unwrap());
        }
        for offset in [0, 2, 80, SEQUENCE + 1, SEQUENCE * 11 + 3] {
            let mut input = control.clone();
            input[offset] ^= 0x80;
            assert!(std::panic::catch_unwind(|| File::open(Arc::new(MemReader(input.into()))).is_err()).unwrap());
        }
        let mut input = control.clone();
        let start = audio_block(0, 3) + 3;
        input[start..start + 5].copy_from_slice(&[0x50, 0x7f, 0, 0xe0, 0x80]);
        assert!(File::open(Arc::new(MemReader(input.into()))).is_err());
        let mut input = control;
        input[start..start + 5].copy_from_slice(&[0x50, 0x50, 0, 0xe0, 0x91]);
        assert!(matches!(File::open(Arc::new(MemReader(input.into()))), Err(MediaError::Unsupported(_))));
    }
}
