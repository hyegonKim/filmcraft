//! WavPack lossless audio.

use std::{io::Write, sync::Arc, sync::atomic::Ordering};

use filmcraft_codecs::audio::MAX_WAVPACK_SAMPLES;
use filmcraft_project::{ItemId, Project};
use filmcraft_render::SourceProvider;
use filmcraft_time::TimeRange;

use crate::audio_out::{AudioOut, interleave};
use crate::{ExportError, ExportSettings, Out, Progress, Result, SampleFormat};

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
    let frames = audio.frames;
    if frames == 0 || frames.saturating_mul(2) > MAX_WAVPACK_SAMPLES {
        return Err(ExportError::Unsupported("WavPack export is empty or exceeds its PCM memory limit".into()));
    }
    let format = settings.audio.sample_format();
    let chunk = i64::from(audio.sr);
    if !settings.part_of_batch {
        progress.total.store(frames.div_ceil(chunk as u64), Ordering::Relaxed);
        progress.set_status("Exporting audio (WavPack)");
    }
    audio.measure(settings, sources, &cancelled)?;
    *progress.loudness.lock().unwrap_or_else(|e| e.into_inner()) = audio.loudness;
    let mut floats = Vec::new();
    let mut integers = Vec::new();
    while !cancelled() {
        let Some(planes) = audio.pull(audio.out.saturating_add(chunk), sources) else { break };
        let pcm = interleave(&planes);
        if format.is_float() {
            floats.extend(pcm.into_iter().map(SampleFormat::float));
        } else {
            integers.extend(pcm.into_iter().map(|s| format.quantise(s)));
        }
        if !settings.part_of_batch {
            progress.done.fetch_add(1, Ordering::Relaxed);
        }
    }
    if cancelled() {
        return Err(ExportError::Cancelled);
    }
    let data = if format.is_float() {
        wavicle::encode_float(audio.channels as u32, audio.sr, &floats)
    } else {
        let params = wavicle::EncodeParams { channels: audio.channels as u32, sample_rate: audio.sr, bits_per_sample: u32::from(format.bits()) };
        wavicle::encode_int(params, &integers)
    }
    .map_err(|e| ExportError::Encode(format!("WavPack: {e}")))?;
    if cancelled() {
        return Err(ExportError::Cancelled);
    }
    let mut out = Out::create(settings)?;
    out.write_all(&data).map_err(|e| ExportError::Io(e.to_string()))?;
    let bytes = out.finish(settings)?;
    if settings.part_of_batch {
        progress.done.store(1, Ordering::Relaxed);
    }
    Ok((bytes, frames))
}
