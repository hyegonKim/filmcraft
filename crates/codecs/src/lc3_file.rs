//! LC3 v1.0.1 audio in the Bluetooth SIG test suite's reference bitstream file.

use std::sync::Arc;

use filmcraft_frame::{AudioBuffer, VideoFrame};
use filmcraft_media::reader::MemReader;
use filmcraft_media::{AudioStreamInfo, FrameRequest, MediaError, MediaInfo, MediaKind, MediaSource, SharedReader, SharedSource};
use filmcraft_time::Tick;
use lc3::{Decoder, MAX_FRAME_BYTES, MIN_FRAME_BYTES};

const HEADER_SIZE: usize = 18;
const MAGIC: [u8; 2] = [0x1c, 0xcc];
const MAX_PACKETS: u64 = 1 << 23;
const SEEK_PREROLL: usize = 16;

struct Packet {
    offset: u64,
    bytes: usize,
}

struct Lc3Source {
    info: MediaInfo,
    reader: SharedReader,
    packets: Vec<Packet>,
    rate: u32,
    codec_rate: u32,
    channels: usize,
    frame_us: u32,
    frame_samples: i64,
    delay: i64,
    samples: i64,
}

impl Lc3Source {
    fn open(name: &str, reader: SharedReader) -> filmcraft_media::Result<Self> {
        let bad = |reason: &str| MediaError::Decode(format!("{name}: LC3: {reason}"));
        let mut header = [0; HEADER_SIZE];
        reader.read_at(0, &mut header).map_err(|e| bad(&e.to_string()))?;
        let read_u16 = |at: usize| u16::from_le_bytes([header[at], header[at + 1]]);
        let mut offset = u64::from(read_u16(2));
        if offset < HEADER_SIZE as u64 || offset > reader.len() {
            return Err(bad("invalid header size"));
        }
        let rate = u32::from(read_u16(4)) * 100;
        let channels = usize::from(read_u16(8));
        let frame_us = u32::from(read_u16(10)) * 10;
        if !matches!(rate, 8_000 | 16_000 | 24_000 | 32_000 | 44_100 | 48_000) || !matches!(frame_us, 7_500 | 10_000) || !(1..=2).contains(&channels) {
            return Err(MediaError::Unsupported(format!("{name}: LC3 supports one or two channels at the LC3 sample rates, with 7.5 or 10 ms frames")));
        }
        if read_u16(12) != 0 {
            return Err(MediaError::Unsupported(format!("{name}: LC3 reference file has unsupported flags")));
        }
        let codec_rate = if rate == 44_100 { 48_000 } else { rate };
        let frame_samples = i64::from(codec_rate) * frame_us as i64 / 1_000_000;
        // Discard the MDCT look-ahead in LC3 v1.0.1 Table 3.1.
        let delay_us = if frame_us == 7_500 { 4_000 } else { 2_500 };
        let delay = i64::from(codec_rate) * delay_us / 1_000_000;
        let samples = i64::from(u32::from_le_bytes([header[14], header[15], header[16], header[17]]));
        if samples == 0 {
            return Err(bad("empty signal"));
        }
        let required = (samples + delay + frame_samples - 1) / frame_samples;
        if required as u64 > MAX_PACKETS || required as u64 > (reader.len() - offset) / (2 + (channels * MIN_FRAME_BYTES) as u64) {
            return Err(bad("invalid or oversized signal length"));
        }
        let mut packets = Vec::new();
        for _ in 0..required {
            let mut size = [0; 2];
            reader.read_at(offset, &mut size).map_err(|e| bad(&e.to_string()))?;
            let bytes = usize::from(u16::from_le_bytes(size));
            if bytes % channels != 0 || !(MIN_FRAME_BYTES..=MAX_FRAME_BYTES).contains(&(bytes / channels)) {
                return Err(bad("invalid packet size"));
            }
            offset += 2;
            packets.push(Packet { offset, bytes });
            offset = offset.checked_add(bytes as u64).filter(|&end| end <= reader.len()).ok_or_else(|| bad("truncated packet"))?;
        }
        let info = MediaInfo {
            name: name.to_owned(),
            kind: MediaKind::AudioOnly,
            duration: Tick::from_units(samples, i64::from(rate)),
            video: None,
            audio_streams: vec![AudioStreamInfo { sample_rate: rate, channels: channels as u32, codec: "LC3".into(), bits_per_sample: None }],
            container: "LC3 reference bitstream".into(),
            start_timecode: None,
            file_size: Some(reader.len()),
        };
        Ok(Self { info, reader, packets, rate, codec_rate, channels, frame_us, frame_samples, delay, samples })
    }

    fn decode_window(&self, first: i64, end: i64) -> filmcraft_media::Result<Vec<Vec<f32>>> {
        let first_packet = ((first + self.delay) / self.frame_samples) as usize;
        let stop_packet = ((end + self.delay + self.frame_samples - 1) / self.frame_samples) as usize;
        let codec_error = |e| MediaError::Decode(format!("LC3: {e}"));
        let mut decoders: Vec<_> =
            (0..self.channels).map(|_| Decoder::new(self.frame_us, self.codec_rate, self.codec_rate)).collect::<Result<_, _>>().map_err(codec_error)?;
        let mut window = vec![vec![0.0; (end - first) as usize]; self.channels];
        let mut data = [0; MAX_FRAME_BYTES * 2];
        let mut pcm = vec![0.0; self.frame_samples as usize];
        for (i, packet) in self.packets.iter().enumerate().take(stop_packet).skip(first_packet.saturating_sub(SEEK_PREROLL)) {
            self.reader.read_at(packet.offset, &mut data[..packet.bytes]).map_err(|e| MediaError::Decode(format!("LC3 packet: {e}")))?;
            let start = i as i64 * self.frame_samples - self.delay;
            let lo = start.max(first);
            let hi = (start + self.frame_samples).min(end);
            for ((dec, out), coded) in decoders.iter_mut().zip(&mut window).zip(data[..packet.bytes].chunks_exact(packet.bytes / self.channels)) {
                dec.decode_f32(Some(coded), &mut pcm).map_err(codec_error)?;
                if lo < hi {
                    out[(lo - first) as usize..(hi - first) as usize].copy_from_slice(&pcm[(lo - start) as usize..(hi - start) as usize]);
                }
            }
        }
        Ok(window)
    }
}

impl MediaSource for Lc3Source {
    fn info(&self) -> &MediaInfo {
        &self.info
    }

    fn video_frame(&self, _req: FrameRequest) -> filmcraft_media::Result<Arc<VideoFrame>> {
        Err(MediaError::NoStream("video"))
    }

    fn audio(&self, start: i64, frames: usize, sample_rate: u32) -> filmcraft_media::Result<AudioBuffer> {
        filmcraft_media::validate_audio_buffer_shape(self.channels, frames)?;
        let needed = filmcraft_media::resample_source_frames(frames, self.rate, sample_rate)?;
        let pos = (start as f64 * (f64::from(self.rate) / f64::from(sample_rate))).floor() as i64;
        let first = pos.max(0);
        let end = pos.saturating_add(i64::try_from(needed).unwrap_or(i64::MAX)).saturating_add(2).min(self.samples);
        let mut audio = AudioBuffer::silence(sample_rate, self.channels, frames);
        if first < end && frames > 0 {
            filmcraft_media::validate_audio_buffer_shape(self.channels, (end - first) as usize)?;
            let window = self.decode_window(first, end)?;
            filmcraft_media::resample_window_into(&window, first, self.rate, start, sample_rate, &mut audio.channels);
        }
        Ok(audio)
    }
}

pub(crate) fn opener(name: &str, bytes: Arc<[u8]>) -> Option<filmcraft_media::Result<SharedSource>> {
    if !bytes.starts_with(&MAGIC) {
        return None;
    }
    Some(Lc3Source::open(name, Arc::new(MemReader(bytes))).map(|s| Arc::new(s) as SharedSource))
}

pub(crate) fn reader_opener(name: &str, head: &[u8], reader: &SharedReader) -> Option<filmcraft_media::Result<SharedSource>> {
    if !head.starts_with(&MAGIC) {
        return None;
    }
    Some(Lc3Source::open(name, reader.clone()).map(|s| Arc::new(s) as SharedSource))
}
