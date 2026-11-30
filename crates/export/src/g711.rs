//! ITU-T G.711 companding, written as mono PCMA or PCMU in a RIFF/WAVE stream.

use std::{io::Write, sync::Arc, sync::atomic::Ordering};

use filmcraft_project::{ItemId, Project};
use filmcraft_render::SourceProvider;
use filmcraft_time::TimeRange;

use crate::audio_out::AudioOut;
use crate::{ExportError, ExportSettings, Format, Out, Progress, Result, SampleFormat};

pub(crate) const RATE: u32 = 8_000;

fn alaw(sample: i32) -> u8 {
    let magnitude = if sample < 0 { (-sample - 1) as u32 } else { sample as u32 };
    let segment = (magnitude | 0xff).ilog2() - 7;
    let mantissa = (magnitude >> (segment.max(1) + 3)) & 15;
    let mask = if sample < 0 { 0x55 } else { 0xd5 };
    ((segment << 4 | mantissa) as u8) ^ mask
}

fn mulaw(sample: i32) -> u8 {
    let magnitude = sample.unsigned_abs().min(32_635) + 132;
    let segment = magnitude.ilog2() - 7;
    let mantissa = (magnitude >> (segment + 3)) & 15;
    let mask = if sample < 0 { 0x7f } else { 0xff };
    ((segment << 4 | mantissa) as u8) ^ mask
}

fn header(frames: u64, tag: u16) -> Result<Vec<u8>> {
    let too_long = || ExportError::Unsupported("G.711 audio exceeds the RIFF size limit".into());
    let data = u32::try_from(frames).map_err(|_| too_long())?;
    let riff_size = data.checked_add(data & 1).and_then(|n| n.checked_add(50)).ok_or_else(too_long)?;
    let mut out = Vec::with_capacity(58);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&18u32.to_le_bytes());
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(b"fact");
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(&data.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data.to_le_bytes());
    Ok(out)
}

pub(crate) fn export(
    project: &Arc<Project>,
    seq: ItemId,
    settings: &ExportSettings,
    range: TimeRange,
    sources: &dyn SourceProvider,
    progress: &Progress,
) -> Result<(u64, u64)> {
    let (tag, encode): (u16, fn(i32) -> u8) = if settings.format == Format::Pcma { (6, alaw) } else { (7, mulaw) };
    let cancelled = || progress.cancel.load(Ordering::Relaxed);
    let mut audio = AudioOut::new(project.clone(), seq, settings, range)?;
    let frames = audio.remaining();
    let header = header(frames, tag)?;
    if !settings.part_of_batch {
        progress.total.store(frames.div_ceil(u64::from(RATE)).max(1), Ordering::Relaxed);
        progress.set_status(format!("Exporting audio ({})", settings.format.label()));
    }
    audio.measure(settings, sources, &cancelled)?;
    *progress.loudness.lock().unwrap_or_else(|e| e.into_inner()) = audio.loudness;
    let mut out = Out::create(settings)?;
    let io = |e: std::io::Error| ExportError::Io(e.to_string());
    out.write_all(&header).map_err(io)?;
    while let Some(planar) = audio.pull(audio.out.saturating_add(i64::from(RATE)), sources) {
        if cancelled() {
            return Err(ExportError::Cancelled);
        }
        let mono = planar.first().ok_or_else(|| ExportError::Encode("G.711 audio mix is missing its mono channel".into()))?;
        let coded: Vec<_> = mono.iter().map(|&sample| encode(SampleFormat::Int16.quantise(sample))).collect();
        out.write_all(&coded).map_err(io)?;
        if !settings.part_of_batch {
            progress.done.fetch_add(1, Ordering::Relaxed);
        }
    }
    if frames & 1 != 0 {
        out.write_all(&[0]).map_err(io)?;
    }
    Ok((out.finish(settings)?, frames))
}
