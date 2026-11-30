//! LC3 v1.0.1 audio in the Bluetooth SIG test suite's reference bitstream file.

use std::{io::Write, sync::Arc, sync::atomic::Ordering};

use filmcraft_project::{ItemId, Project};
use filmcraft_render::SourceProvider;
use filmcraft_time::TimeRange;
use lc3::Encoder;

use crate::audio_out::AudioOut;
use crate::{ExportError, ExportSettings, Out, Progress, Result};

pub(crate) const RATE: u32 = 48_000;
const FRAME_US: u32 = 10_000;
const FRAME_SAMPLES: usize = (RATE / 100) as usize;
const LOOKAHEAD_SAMPLES: u32 = RATE / 400;
const MAX_PACKETS: u64 = 1 << 23;

fn header(channels: u16, kbps: u16, frames: u32) -> [u8; 18] {
    let mut head = [0; 18];
    head[..2].copy_from_slice(&0xcc1cu16.to_le_bytes());
    head[2..4].copy_from_slice(&18u16.to_le_bytes());
    head[4..6].copy_from_slice(&((RATE / 100) as u16).to_le_bytes());
    head[6..8].copy_from_slice(&(kbps * 10).to_le_bytes());
    head[8..10].copy_from_slice(&channels.to_le_bytes());
    head[10..12].copy_from_slice(&((FRAME_US / 10) as u16).to_le_bytes());
    head[14..].copy_from_slice(&frames.to_le_bytes());
    head
}

pub(crate) fn export(
    project: &Arc<Project>,
    seq: ItemId,
    settings: &ExportSettings,
    range: TimeRange,
    sources: &dyn SourceProvider,
    progress: &Progress,
) -> Result<(u64, u64)> {
    let cancelled = || progress.cancel.load(Ordering::Relaxed);
    let mut audio = AudioOut::new(project.clone(), seq, settings, range)?;
    let frames = u32::try_from(audio.frames).map_err(|_| ExportError::Unsupported("LC3 export exceeds the reference file duration limit".into()))?;
    if frames == 0 {
        return Err(ExportError::Unsupported("LC3 export requires at least one audio sample".into()));
    }
    let packets = (u64::from(frames) + u64::from(LOOKAHEAD_SAMPLES)).div_ceil(FRAME_SAMPLES as u64);
    if packets > MAX_PACKETS {
        return Err(ExportError::Unsupported("LC3 export exceeds the reference file packet limit".into()));
    }
    let kbps = settings.lc3_bitrate_kbps();
    let coded_bytes = kbps as usize * 5 / 4;
    let encode_error = |e| ExportError::Encode(format!("LC3: {e}"));
    let mut encoders: Vec<_> = (0..audio.channels).map(|_| Encoder::new(FRAME_US, RATE, RATE)).collect::<std::result::Result<_, _>>().map_err(encode_error)?;
    if !settings.part_of_batch {
        progress.total.store(packets, Ordering::Relaxed);
        progress.set_status("Exporting audio (LC3)");
    }
    audio.measure(settings, sources, &cancelled)?;
    *progress.loudness.lock().unwrap_or_else(|e| e.into_inner()) = audio.loudness;
    let io = |e: std::io::Error| ExportError::Io(e.to_string());
    let mut out = Out::create(settings)?;
    out.write_all(&header(audio.channels as u16, kbps as u16, frames)).map_err(io)?;
    let mut packet = vec![0; coded_bytes + 2];
    packet[..2].copy_from_slice(&(coded_bytes as u16).to_le_bytes());
    let channel_bytes = coded_bytes / audio.channels;
    let mut pcm = vec![0.0; FRAME_SAMPLES];
    for _ in 0..packets {
        if cancelled() {
            return Err(ExportError::Cancelled);
        }
        let planes = audio.pull(audio.out.saturating_add(FRAME_SAMPLES as i64), sources);
        for (c, (encoder, coded)) in encoders.iter_mut().zip(packet[2..].chunks_exact_mut(channel_bytes)).enumerate() {
            pcm.fill(0.0);
            if let Some(plane) = planes.as_ref().and_then(|planes| planes.get(c)) {
                for (out, &sample) in pcm.iter_mut().zip(plane) {
                    *out = if sample.is_finite() { sample.clamp(-1.0, 1.0) } else { 0.0 };
                }
            }
            encoder.encode_f32(&pcm, coded).map_err(encode_error)?;
        }
        out.write_all(&packet).map_err(io)?;
        if !settings.part_of_batch {
            progress.done.fetch_add(1, Ordering::Relaxed);
        }
    }
    Ok((out.finish(settings)?, u64::from(frames)))
}
